//! "我的软件" — the local library.
//!
//! Everything installed on the machine, not just what the store happens to
//! sell: the list comes from the same Uninstall-registry walk that feeds the
//! update matcher. Each row can be launched, revealed in Explorer, updated
//! through the normal download path, or removed with the vendor's own
//! uninstaller after an explicit confirmation.

use std::path::PathBuf;

use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    IDYES, MB_ICONWARNING, MB_YESNO, MessageBoxW, SW_SHOWNORMAL,
};
use windows::core::{HSTRING, PCWSTR, w};

use crate::app::{
    AppState, BTN_H, FocusHit, GAP, HIT_LIB_LOCATE, HIT_LIB_OPEN, HIT_LIB_REFRESH,
    HIT_LIB_UNINSTALL, HIT_LIB_UPDATE, Mode, NAV_W, PAD, ROW_H, STATUS_H, TOP_H, draw_button,
    in_rect,
};
use crate::downloads;
use crate::gfx;
use crate::installed::{self, Installed};

/// One row of the page. Built once per scan so painting does no registry or
/// catalog matching work.
#[derive(Clone)]
pub struct LibRow {
    pub name: String,
    pub version: String,
    pub publisher: String,
    pub launch: Option<PathBuf>,
    /// File the shell draws the row's icon from (an `.exe`, or the vendor's
    /// `.ico`/`.dll` when `DisplayIcon` points at one).
    pub icon: Option<PathBuf>,
    pub uninstall: Option<String>,
    /// Set when the store catalog knows a newer build: (url, version, sha256).
    pub update: Option<(String, String, Option<String>)>,
}

impl AppState {
    /// Rebuild the row list from the current inventory and catalog snapshot.
    /// Called on page entry and on "刷新"; the registry walk is the only I/O.
    pub fn rebuild_library(&mut self) {
        // A product can leave several uninstall keys behind (superseded JetBrains
        // IDEs, split Python interpreter/components). Show only the newest row
        // per product series so the library doesn't list the same app twice.
        let apps = keep_newest_per_series(self.inventory.apps());
        // Normalize the catalog once for the whole page; doing it per row
        // meant ~150 × 850 string pairs allocated on every entry to "我的软件".
        let catalog_norm: Vec<String> = self
            .update_catalog
            .iter()
            .map(|a| installed::normalize(&a.name))
            .collect();
        // The update page groups local rows by the catalog row they match and
        // compares against the *highest* local version in that group. The
        // library must do the same, or a superseded old row (e.g. IDEA 2025.2
        // after 2026.2 was installed) keeps offering an update the update page
        // correctly suppresses. Compute the per-catalog-row local ceiling once.
        let local_ceiling = local_version_ceiling(&apps, &self.update_catalog, &catalog_norm);
        let mut rows = Vec::with_capacity(apps.len());
        for a in &apps {
            rows.push(lib_row(
                a,
                &self.update_catalog,
                &catalog_norm,
                &local_ceiling,
            ));
        }
        self.lib_rows = rows;
        // A new scan can point a row at a different executable (an update in
        // place), so whatever the shell answered for the old one is stale.
        self.lib_icon_wanted.clear();
        self.lib_icon_failed.clear();
    }

    pub fn show_library(&mut self) {
        // A scan touches every uninstall key (tens of ms). Reuse a fresh
        // snapshot for the first paint and refresh off-thread when stale.
        if self.last_local_scan.elapsed().as_secs() > 60 || self.lib_rows.is_empty() {
            self.background_local_scan();
        }
        self.rebuild_library();
        self.scroll = 0;
        self.mode = Mode::Library;
        self.focus_search = false;
        let upd = self.lib_rows.iter().filter(|r| r.update.is_some()).count();
        self.status = format!(
            "我的软件  ·  {} 个已安装  ·  {} 个可更新",
            self.lib_rows.len(),
            upd
        );
        self.invalidate();
    }

    pub(crate) fn lib_row_rect(&self, i: usize) -> Option<D2D_RECT_F> {
        let w = self.width as f32;
        let h = self.height as f32;
        let x0 = NAV_W + PAD;
        let x1 = w - PAD;
        if x1 <= x0 {
            return None;
        }
        let top = TOP_H + 84.0 + i as f32 * (ROW_H + GAP) - self.scroll_px();
        if top + ROW_H < TOP_H + 70.0 || top > h - STATUS_H {
            return None;
        }
        Some(gfx::rect(x0, top, x1, top + ROW_H))
    }

    /// Four fixed slots, right-aligned: [更新] [打开] [定位] [卸载]. The update
    /// slot is only hit-tested when the row actually has one.
    pub(crate) fn lib_buttons(r: D2D_RECT_F) -> [D2D_RECT_F; 4] {
        // 58 px is enough for the two-character labels at 13 px and leaves the
        // name band wide enough for long product names ("AMD Chipset Software").
        let mut out = [gfx::rect(0.0, 0.0, 0.0, 0.0); 4];
        for (i, slot) in out.iter_mut().enumerate() {
            let x1 = r.right - 16.0 - i as f32 * 66.0;
            *slot = gfx::rect(x1 - 58.0, r.top + 26.0, x1, r.top + 26.0 + BTN_H);
        }
        out
    }

    pub(crate) fn lib_max_scroll(&self) -> i32 {
        let visible = (self.height as f32 - TOP_H - STATUS_H - 110.0).max(0.0);
        let content = self.lib_rows.len() as f32 * (ROW_H + GAP);
        (content - visible).max(0.0) as i32
    }

    pub(crate) fn render_library(&mut self, w: f32, _h: f32) {
        let p = self.gfx.pal;
        let total = self.lib_rows.len();
        let updatable = self.lib_rows.iter().filter(|r| r.update.is_some()).count();
        self.gfx.text(
            "我的软件",
            gfx::rect(NAV_W + PAD, TOP_H + 12.0, w - 260.0, TOP_H + 44.0),
            19,
            true,
            p.text,
        );
        let sub = if total == 0 {
            "尚未扫描到已安装软件".to_string()
        } else if updatable > 0 {
            format!(
                "{} 个已安装  ·  {} 个可更新  ·  含商店目录之外的软件",
                total, updatable
            )
        } else {
            format!(
                "{} 个已安装  ·  全部为最新  ·  只在本机读取，不上传任何数据",
                total
            )
        };
        self.gfx.text(
            &sub,
            gfx::rect(
                NAV_W + PAD,
                TOP_H + 44.0,
                (w - 260.0).max(NAV_W + PAD + 120.0),
                TOP_H + 68.0,
            ),
            11,
            false,
            p.sub,
        );
        let refresh = gfx::rect(w - 156.0, TOP_H + 16.0, w - PAD, TOP_H + 16.0 + BTN_H);
        draw_button(
            &mut self.gfx,
            p,
            refresh,
            "刷新列表",
            false,
            self.hover == Some((HIT_LIB_REFRESH, 0)),
            false,
        );

        if total == 0 {
            let card = gfx::rect(NAV_W + PAD, TOP_H + 108.0, w - PAD, TOP_H + 220.0);
            self.gfx.vgradient(
                card,
                16.0,
                p.accent_soft.mix(p.accent, 0.12),
                p.accent_soft.mix(p.card, 0.20),
            );
            self.gfx.outline(card, 16.0, p.accent.with_alpha(0.18), 0.9);
            self.gfx.text(
                "还没有可显示的软件",
                gfx::rect(
                    card.left + 28.0,
                    card.top + 24.0,
                    card.right - 28.0,
                    card.top + 58.0,
                ),
                17,
                true,
                p.text,
            );
            self.gfx.text(
                "点「刷新列表」重新读取本机卸载项",
                gfx::rect(
                    card.left + 28.0,
                    card.top + 62.0,
                    card.right - 28.0,
                    card.top + 92.0,
                ),
                12,
                false,
                p.sub,
            );
            return;
        }

        self.gfx.push_clip(gfx::rect(
            NAV_W,
            TOP_H + 72.0,
            w,
            self.height as f32 - STATUS_H,
        ));
        for i in 0..self.lib_rows.len() {
            let Some(r) = self.lib_row_rect(i) else {
                continue;
            };
            let row = self.lib_rows[i].clone();
            let hovered = self.hover.is_some_and(|(k, n)| n == i && is_lib_hit(k));
            self.gfx
                .round(r, 12.0, if hovered { p.hover } else { p.card });
            self.gfx
                .outline(r, 12.0, p.border, if hovered { 1.2 } else { 0.8 });

            let icon = gfx::rect(r.left + 16.0, r.top + 16.0, r.left + 68.0, r.top + 68.0);
            // The vendor's own icon, extracted from the executable the row
            // launches. Rows without one keep the tinted letter tile, which is
            // also what shows for the first frames after the page opens.
            let drawn = match row.icon.as_ref() {
                Some(p) => self
                    .gfx
                    .bitmap(&crate::app::lib_icon_key(&p.to_string_lossy()), icon),
                None => false,
            };
            if !drawn {
                let (tile, ink) = crate::app::monogram_colors(&p, &row.name);
                self.gfx.round(icon, 12.0, tile);
                let ch: String = row.name.chars().take(1).collect();
                self.gfx.center_text(&ch, icon, 22, true, ink);
            }

            let slots = Self::lib_buttons(r);
            // Text stops before the left-most button; the "更新" slot is on the
            // far right, so it never pushes the name band around.
            let text_right = slots[3].left - 12.0;
            self.gfx.text(
                &row.name,
                gfx::rect(r.left + 84.0, r.top + 16.0, text_right, r.top + 42.0),
                15,
                true,
                p.text,
            );
            let mut meta = Vec::new();
            if !row.version.trim().is_empty() {
                meta.push(format!("版本 {}", row.version));
            }
            if !row.publisher.trim().is_empty() {
                meta.push(row.publisher.clone());
            }
            if let Some((_, latest, _)) = &row.update {
                meta.push(format!("可更新到 {}", latest));
            }
            self.gfx.text(
                &meta.join("  ·  "),
                gfx::rect(r.left + 84.0, r.top + 44.0, text_right, r.top + 68.0),
                11,
                false,
                if row.update.is_some() {
                    p.warning
                } else {
                    p.sub
                },
            );

            if row.update.is_some() {
                draw_button(
                    &mut self.gfx,
                    p,
                    slots[0],
                    "更新",
                    true,
                    self.hover == Some((HIT_LIB_UPDATE, i)),
                    false,
                );
            }
            let can_open = row.launch.is_some();
            draw_button(
                &mut self.gfx,
                p,
                slots[1],
                "打开",
                false,
                self.hover == Some((HIT_LIB_OPEN, i)),
                !can_open,
            );
            draw_button(
                &mut self.gfx,
                p,
                slots[2],
                "定位",
                false,
                self.hover == Some((HIT_LIB_LOCATE, i)),
                !can_open,
            );
            draw_button(
                &mut self.gfx,
                p,
                slots[3],
                "卸载",
                false,
                self.hover == Some((HIT_LIB_UNINSTALL, i)),
                row.uninstall.is_none(),
            );
        }
        self.gfx.pop_clip();
        // Rows that still have no bitmap ask the shell for one; the call is
        // throttled and only queues keys it has not already requested, so this
        // costs nothing on a repaint where everything is drawn.
        self.queue_library_icons();
    }
}

fn is_lib_hit(k: u8) -> bool {
    matches!(
        k,
        HIT_LIB_OPEN | HIT_LIB_LOCATE | HIT_LIB_UNINSTALL | HIT_LIB_UPDATE
    )
}

pub(crate) fn focus_targets(st: &AppState) -> Vec<FocusHit> {
    let w = st.width as f32;
    let mut out = Vec::with_capacity(1 + st.lib_rows.len() * 4);
    out.push(FocusHit::new(
        gfx::rect(w - 156.0, TOP_H + 16.0, w - PAD, TOP_H + 16.0 + BTN_H),
        HIT_LIB_REFRESH,
        0,
    ));
    for i in 0..st.lib_rows.len() {
        let Some(r) = st.lib_row_rect(i) else {
            continue;
        };
        let slots = AppState::lib_buttons(r);
        if st.lib_rows[i].update.is_some() {
            out.push(FocusHit::new(slots[0], HIT_LIB_UPDATE, i));
        }
        out.push(FocusHit::new(slots[1], HIT_LIB_OPEN, i));
        out.push(FocusHit::new(slots[2], HIT_LIB_LOCATE, i));
        out.push(FocusHit::new(slots[3], HIT_LIB_UNINSTALL, i));
    }
    out
}

pub(crate) fn hit_targets(st: &AppState, x: f32, y: f32) -> Option<(u8, usize)> {
    let w = st.width as f32;
    if in_rect(
        x,
        y,
        gfx::rect(w - 156.0, TOP_H + 16.0, w - PAD, TOP_H + 16.0 + BTN_H),
    ) {
        return Some((HIT_LIB_REFRESH, 0));
    }
    for i in 0..st.lib_rows.len() {
        let Some(r) = st.lib_row_rect(i) else {
            continue;
        };
        let slots = AppState::lib_buttons(r);
        if st.lib_rows[i].update.is_some() && in_rect(x, y, slots[0]) {
            return Some((HIT_LIB_UPDATE, i));
        }
        if in_rect(x, y, slots[1]) {
            return Some((HIT_LIB_OPEN, i));
        }
        if in_rect(x, y, slots[2]) {
            return Some((HIT_LIB_LOCATE, i));
        }
        if in_rect(x, y, slots[3]) {
            return Some((HIT_LIB_UNINSTALL, i));
        }
    }
    None
}

pub(crate) fn apply(st: &mut AppState, kind: u8, i: usize) {
    if kind == HIT_LIB_REFRESH {
        st.background_local_scan();
        st.rebuild_library();
        st.status = format!("正在后台刷新本机软件  ·  当前 {} 个", st.lib_rows.len());
        st.invalidate();
        return;
    }
    let Some(row) = st.lib_rows.get(i).cloned() else {
        return;
    };
    match kind {
        HIT_LIB_OPEN => {
            let Some(path) = row.launch else {
                return;
            };
            let mut cmd = std::process::Command::new(&path);
            if let Some(dir) = path.parent() {
                cmd.current_dir(dir);
            }
            st.status = match cmd.spawn() {
                Ok(_) => format!("已启动 {}", row.name),
                Err(e) => format!("无法启动 {}：{}", row.name, e),
            };
        }
        HIT_LIB_LOCATE => {
            let Some(path) = row.launch else {
                return;
            };
            downloads::open_folder(&path.to_string_lossy());
            st.status = format!("已在资源管理器中定位 {}", row.name);
        }
        HIT_LIB_UNINSTALL => {
            let Some(cmd) = row.uninstall.clone() else {
                return;
            };
            // Removing software is destructive and irreversible: ask first,
            // in a real modal, and only then hand over to the vendor's own
            // uninstaller (never to the shop's own code).
            let text = format!(
                "确定要卸载「{}」吗？\n\n将运行软件自带的卸载程序，此操作不可撤销。",
                row.name
            );
            let yes = unsafe {
                MessageBoxW(
                    Some(st.hwnd),
                    &HSTRING::from(text),
                    w!("卸载确认"),
                    MB_YESNO | MB_ICONWARNING,
                ) == IDYES
            };
            if !yes {
                st.status = format!("已取消卸载 {}", row.name);
                st.invalidate();
                return;
            }
            match run_uninstaller(&cmd) {
                Ok(()) => {
                    st.status = format!("已启动 {} 的卸载程序，完成后可点「刷新列表」", row.name);
                }
                Err(e) => {
                    st.status = format!("无法启动卸载程序：{}", e);
                }
            }
        }
        HIT_LIB_UPDATE => {
            let Some((url, latest, hash)) = row.update.clone() else {
                return;
            };
            let id = st.new_download(&row.name, &url, None, hash, None, false);
            st.start_task(id);
            st.status = format!("开始下载 {} {} 的安装包…", row.name, latest);
        }
        _ => {}
    }
    st.invalidate();
}

/// Vendors ship uninstall strings in every shape: quoted exe with arguments,
/// bare exe, or a `MsiExec.exe` command line. Handing the raw string to
/// `cmd /C` preserves all of them; the executable itself is never rewritten.
fn run_uninstaller(cmd: &str) -> Result<(), String> {
    let line = HSTRING::from(format!("/C {}", cmd));
    let r = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            w!("cmd.exe"),
            &line,
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    // ShellExecuteW returns a value > 32 on success.
    if r.0 as isize > 32 {
        Ok(())
    } else {
        Err(format!("无法启动该程序（错误码 {}）", r.0 as isize))
    }
}

/// Product-series key: the normalized name up to (but excluding) its first
/// purely numeric token. Version-qualified uninstall keys then collapse onto
/// the same series — `intellij idea 2025 2 5` and `intellij idea 2026 2 2`
/// both become `intellij idea`; `python 3 14 4` and `python 3 15 0 core
/// interpreter` both become `python`. Names without a leading numeric token
/// (`google chrome`, `microsoft edge webview2`) keep their full key.
fn series_key(i: &Installed) -> String {
    let norm = installed::normalize(&i.name);
    // Side-by-side families: several versions/genuinely different products
    // share a prefix but must stay as separate cards (x86/x64 VC++ runtimes,
    // Java 8 + 21, .NET 6 + 8, VS 2019 + 2022). Their "versions" are features
    // users install together, not a superseded copy to be hidden.
    const SIDE_BY_SIDE: [&str; 6] = [
        "microsoft visual c",
        "microsoft visual studio",
        "java",
        "net",
        "redistributable",
        "runtime",
    ];
    if SIDE_BY_SIDE
        .iter()
        .any(|k| norm == *k || norm.starts_with(&format!("{} ", k)))
    {
        // Use the raw name (lowercased) so x86/x64 and other distinctions that
        // `normalize` strips are preserved — each variant stays its own card.
        return i.name.to_lowercase();
    }
    let words: Vec<&str> = norm.split_whitespace().collect();
    let cut = words
        .iter()
        .position(|w| !w.is_empty() && w.chars().all(|c| c.is_ascii_digit()));
    match cut {
        Some(n) if n > 0 => words[..n].join(" "),
        _ => norm,
    }
}

/// Keep only the newest installed row per product series. Superseded versions
/// leave stale uninstall keys that would otherwise show up as duplicate cards
/// ("IntelliJ IDEA 2025.2.5" next to the installed 2026.2.2). The highest
/// version wins. On a tie, prefer the row that has a real executable: Python's
/// split components all report the same version but the child keys carry no
/// DisplayIcon, so keeping one of them would grey out "打开/定位" while the
/// interpreter row next to it is the one that actually launches.
fn keep_newest_per_series(apps: &[Installed]) -> Vec<Installed> {
    let mut by_series: Vec<(String, Installed)> = Vec::new();
    for a in apps {
        let key = series_key(a);
        match by_series.iter_mut().find(|(k, _)| *k == key) {
            Some((_, kept)) => {
                let newer = installed::is_newer(&a.version, &kept.version);
                let same_but_runnable = a.version == kept.version
                    && installed::launch_path(a).is_some()
                    && installed::launch_path(kept).is_none();
                if newer || same_but_runnable {
                    *kept = a.clone();
                }
            }
            None => by_series.push((key, a.clone())),
        }
    }
    by_series.into_iter().map(|(_, a)| a).collect()
}

/// For each catalog row, the highest version of any local app that matches it.
///
/// One product can leave several uninstall keys behind — a superseded JetBrains
/// IDE, or Python's split interpreter/components. Comparing each local row to
/// the catalog on its own offers an update even when a newer sibling is already
/// installed. The update page groups by catalog row and uses this ceiling; the
/// library has to agree or it shows buttons the update page does not.
fn local_version_ceiling(
    local: &[Installed],
    catalog: &[crate::model::App],
    catalog_norm: &[String],
) -> Vec<Option<String>> {
    let local_norm: Vec<String> = local
        .iter()
        .map(|l| installed::normalize(&l.name))
        .collect();
    let mut ceiling: Vec<Option<String>> = vec![None; catalog.len()];
    for (ci, _) in catalog.iter().enumerate() {
        for (li, l) in local.iter().enumerate() {
            if l.version.trim().is_empty()
                || !installed::matches_normalized(&catalog_norm[ci], &local_norm[li])
            {
                continue;
            }
            let higher = ceiling[ci]
                .as_deref()
                .is_none_or(|old| installed::is_newer(&l.version, old));
            if higher {
                ceiling[ci] = Some(l.version.clone());
            }
        }
    }
    ceiling
}

/// Best matching catalog entry for a local app, if it is strictly newer than
/// the highest local version of that same product (`local_ceiling`). This
/// mirrors `update::match_updates` so the library and the update page never
/// disagree about what can be updated.
fn best_update(
    catalog: &[crate::model::App],
    catalog_norm: &[String],
    local: &Installed,
    local_ceiling: &[Option<String>],
) -> Option<(String, String, Option<String>)> {
    let local_norm = installed::normalize(&local.name);
    let mut best: Option<usize> = None;
    for (ci, (a, n)) in catalog.iter().zip(catalog_norm).enumerate() {
        let Some(v) = a.version.as_deref() else {
            continue;
        };
        if v.trim().is_empty() || !installed::matches_normalized(n, &local_norm) {
            continue;
        }
        let better = best
            .and_then(|b| catalog[b].version.as_deref())
            .is_none_or(|old| installed::is_newer(v, old));
        if better {
            best = Some(ci);
        }
    }
    let ci = best?;
    let a = &catalog[ci];
    let latest = a.version.clone().unwrap_or_default();
    let current = local_ceiling
        .get(ci)
        .and_then(|c| c.as_deref())
        .unwrap_or(&local.version);
    if !installed::is_newer(&latest, current) {
        return None;
    }
    Some((a.download_url(), latest, a.hash.clone()))
}

fn lib_row(
    a: &Installed,
    catalog: &[crate::model::App],
    catalog_norm: &[String],
    local_ceiling: &[Option<String>],
) -> LibRow {
    let launch = installed::launch_path(a);
    LibRow {
        name: a.name.clone(),
        version: a.version.clone(),
        publisher: a.publisher.clone().unwrap_or_default(),
        // DisplayIcon first: it is what the vendor considers its logo, and it
        // can be an .ico or a .dll resource. The launch path is the fallback
        // for keys that only publish `InstallLocation`.
        icon: installed::icon_image(a).or_else(|| launch.clone()),
        launch,
        uninstall: a.uninstall.clone(),
        update: best_update(catalog, catalog_norm, a, local_ceiling),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::App;

    /// Diagnostic against this machine's real registry + catalog: the reported
    /// IDEA/Python rows must collapse to one card each and offer no update,
    /// because the newest version is already installed.
    #[test]
    #[ignore = "requires this machine's real AllStore cache"]
    fn diag_real_library_has_no_duplicate_or_stale_updates() {
        let catalog = crate::catcache::load().expect("catalog cache").apps;
        let catalog_norm: Vec<String> = catalog
            .iter()
            .map(|a| installed::normalize(&a.name))
            .collect();
        let raw = installed::scan();
        let apps = keep_newest_per_series(&raw);
        let ceiling = local_version_ceiling(&apps, &catalog, &catalog_norm);

        let idea: Vec<&Installed> = apps
            .iter()
            .filter(|a| a.name.to_ascii_lowercase().contains("intellij idea"))
            .collect();
        println!(
            "IDEA cards: {:?}",
            idea.iter().map(|a| &a.name).collect::<Vec<_>>()
        );
        assert_eq!(idea.len(), 1, "IDEA should be a single merged card");

        let python: Vec<&Installed> = apps
            .iter()
            .filter(|a| a.name.to_ascii_lowercase().starts_with("python"))
            .collect();
        println!(
            "Python cards: {:?}",
            python.iter().map(|a| &a.name).collect::<Vec<_>>()
        );
        for a in idea.iter().chain(python.iter()) {
            let u = best_update(&catalog, &catalog_norm, a, &ceiling);
            println!(
                "  {} {} -> {:?}",
                a.name,
                a.version,
                u.as_ref().map(|x| &x.1)
            );
            assert!(u.is_none(), "{} should not offer an update", a.name);
        }
    }

    /// Dump the exact launch path the locate button receives for every card.
    #[test]
    #[ignore = "diagnostic: prints real installed launch paths"]
    fn diag_locate_paths() {
        let raw = installed::scan();
        let apps = keep_newest_per_series(&raw);
        println!("total cards: {}", apps.len());
        for a in &apps {
            let launch = installed::launch_path(a);
            match &launch {
                Some(p) => println!("LOCATE {:22} => {:?}", a.name, p),
                None => println!(
                    "NO-PATH {:22} icon={:?} loc={:?}",
                    a.name, a.icon, a.location
                ),
            }
        }
    }

    fn app(name: &str, ver: &str) -> App {
        App {
            id: "L1".into(),
            name: name.into(),
            version: Some(ver.into()),
            dl_a: Some("https://cdn/x.exe".into()),
            ..Default::default()
        }
    }

    #[test]
    fn only_strictly_newer_versions_offer_an_update() {
        let catalog = vec![app("微信 Windows 版", "3.9.10"), app("QQ", "9.9.37")];
        let newer = Installed {
            name: "微信".into(),
            version: "3.9.8".into(),
            ..Default::default()
        };
        let same = Installed {
            name: "QQ".into(),
            version: "9.9.37".into(),
            ..Default::default()
        };
        let unknown = Installed {
            name: "未知软件".into(),
            version: "1.0".into(),
            ..Default::default()
        };
        let local = vec![newer.clone(), same.clone(), unknown.clone()];
        let norm: Vec<String> = catalog
            .iter()
            .map(|a| installed::normalize(&a.name))
            .collect();
        let ceiling = local_version_ceiling(&local, &catalog, &norm);
        assert_eq!(
            best_update(&catalog, &norm, &newer, &ceiling),
            Some(("https://cdn/x.exe".to_string(), "3.9.10".to_string(), None,))
        );
        assert!(best_update(&catalog, &norm, &same, &ceiling).is_none());
        assert!(best_update(&catalog, &norm, &unknown, &ceiling).is_none());
    }

    /// Reported case: IDEA 2026.2 was installed but the superseded 2025.2
    /// uninstall key remained. The old row must not offer an update to the
    /// version already installed, matching what the update page shows.
    #[test]
    fn superseded_old_row_does_not_offer_the_installed_update() {
        let catalog = vec![app("IntelliJ IDEA", "262.10315.125")];
        let old = Installed {
            name: "IntelliJ IDEA 2025.2.5".into(),
            version: "252.28238.7".into(),
            ..Default::default()
        };
        let current = Installed {
            name: "IntelliJ IDEA 2026.2.2".into(),
            version: "262.10315.125".into(),
            ..Default::default()
        };
        let local = vec![old.clone(), current.clone()];
        let norm: Vec<String> = catalog
            .iter()
            .map(|a| installed::normalize(&a.name))
            .collect();
        let ceiling = local_version_ceiling(&local, &catalog, &norm);
        // Both rows share their catalog product; its local ceiling is the
        // already-installed 262, so neither row offers an update.
        assert_eq!(ceiling[0].as_deref(), Some("262.10315.125"));
        assert!(best_update(&catalog, &norm, &old, &ceiling).is_none());
        assert!(best_update(&catalog, &norm, &current, &ceiling).is_none());
    }

    /// Python leaves split uninstall keys (interpreter + components). A newer
    /// component must suppress the update hint on the older interpreter row.
    #[test]
    fn newer_sibling_suppresses_update_on_older_row() {
        let catalog = vec![app("Python", "3.15.150.0")];
        let old = Installed {
            name: "Python 3.14.4".into(),
            version: "3.14-64".into(),
            ..Default::default()
        };
        let new = Installed {
            name: "Python 3.15.0 Core Interpreter (64-bit)".into(),
            version: "3.15.150.0".into(),
            ..Default::default()
        };
        let local = vec![old.clone(), new];
        let norm: Vec<String> = catalog
            .iter()
            .map(|a| installed::normalize(&a.name))
            .collect();
        let ceiling = local_version_ceiling(&local, &catalog, &norm);
        assert!(best_update(&catalog, &norm, &old, &ceiling).is_none());
    }

    #[test]
    fn only_newest_row_per_series_survives() {
        let old = Installed {
            name: "IntelliJ IDEA 2025.2.5".into(),
            version: "252.28238.7".into(),
            ..Default::default()
        };
        let current = Installed {
            name: "IntelliJ IDEA 2026.2.2".into(),
            version: "262.10315.125".into(),
            ..Default::default()
        };
        let chrome = Installed {
            name: "Google Chrome".into(),
            version: "158.0.8127.108".into(),
            ..Default::default()
        };
        let webview = Installed {
            name: "Microsoft Edge WebView2".into(),
            version: "1.0.0".into(),
            ..Default::default()
        };
        let edge = Installed {
            name: "Microsoft Edge".into(),
            version: "158.0.0".into(),
            ..Default::default()
        };
        let kept = keep_newest_per_series(&[old, current, chrome, webview, edge]);
        // Five inputs -> four series: the two IDEs collapse, Edge and its
        // WebView2 component stay distinct, Chrome stays distinct.
        assert_eq!(kept.len(), 4);
        assert!(kept.iter().any(|a| a.name == "IntelliJ IDEA 2026.2.2"));
        assert!(!kept.iter().any(|a| a.name == "IntelliJ IDEA 2025.2.5"));
        assert!(kept.iter().any(|a| a.name == "Google Chrome"));
        assert!(kept.iter().any(|a| a.name == "Microsoft Edge WebView2"));
        assert!(kept.iter().any(|a| a.name == "Microsoft Edge"));
    }

    #[test]
    fn side_by_side_families_are_not_merged() {
        // VC++ x86/x64, Java 8/21, .NET 6/8 and VS 2019/2022 are installed
        // together on purpose; collapsing them would hide real dependencies.
        let vcx64 = Installed {
            name: "Microsoft Visual C++ 2015-2022 Redistributable (x64)".into(),
            version: "14.40".into(),
            ..Default::default()
        };
        let vcx86 = Installed {
            name: "Microsoft Visual C++ 2015-2022 Redistributable (x86)".into(),
            version: "14.40".into(),
            ..Default::default()
        };
        let java8 = Installed {
            name: "Java 8 Update 401".into(),
            version: "8.0.4010.10".into(),
            ..Default::default()
        };
        let java21 = Installed {
            name: "Java 21.0.1".into(),
            version: "21.0.1".into(),
            ..Default::default()
        };
        let net6 = Installed {
            name: ".NET 6.0 Runtime".into(),
            version: "6.0.36".into(),
            ..Default::default()
        };
        let net8 = Installed {
            name: ".NET 8.0 Runtime".into(),
            version: "8.0.10".into(),
            ..Default::default()
        };
        let kept = keep_newest_per_series(&[vcx64, vcx86, java8, java21, net6, net8]);
        assert_eq!(kept.len(), 6, "all side-by-side runtimes must survive");
    }

    #[test]
    fn same_version_prefers_the_row_that_can_launch() {
        // Python's version-qualified components all report 3.15.150.0 but only
        // the interpreter key carries a real executable. Keep that one so the
        // merged card still has working 打开/定位 buttons.
        let component = Installed {
            name: "Python 3.15.0 Core Interpreter (64-bit)".into(),
            version: "3.15.150.0".into(),
            ..Default::default()
        };
        let runnable = Installed {
            name: "Python 3.15.0 (64-bit)".into(),
            version: "3.15.150.0".into(),
            icon: Some(r"C:\Windows\System32\notepad.exe".into()),
            ..Default::default()
        };
        let kept = keep_newest_per_series(&[component, runnable]);
        assert_eq!(kept.len(), 1);
        assert!(installed::launch_path(&kept[0]).is_some());
    }

    #[test]
    fn row_buttons_stay_inside_the_row() {
        let r = gfx::rect(216.0, 200.0, 1000.0, 284.0);
        let slots = AppState::lib_buttons(r);
        for (i, s) in slots.iter().enumerate() {
            assert!(s.right <= r.right - 16.0 + 0.01, "slot {i} overflows right");
            assert!(s.left > r.left, "slot {i} overflows left");
            assert!(s.top > r.top && s.bottom < r.bottom, "slot {i} vertical");
            if i > 0 {
                assert!(
                    s.right < slots[i - 1].left,
                    "slot {i} overlaps slot {}",
                    i - 1
                );
            }
        }
    }
}
