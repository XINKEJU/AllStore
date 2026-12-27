//! Layout geometry and Direct2D painting for every page of the window.

use super::*;

/// Everything the card painter needs to know about a download task, copied
/// out of `downloads` before the loop so painting can hold `&mut gfx`.
/// A visible card that needs the live painter this frame (hover, entry
/// motion, a download, or a steady card whose tile missed the warming budget).
struct LiveCard {
    i: usize,
    card: (f32, f32, f32, f32),
    hov: f32,
    glow: f32,
    eased: f32,
    button_hover: bool,
}

#[derive(Clone)]
struct CardTask {
    state: DlState,
    frac: f32,
    pct: String,
    installing: bool,
    note: Option<String>,
    error: Option<String>,
}

/// Hash every input that can change how a steady card looks. Two frames with
/// the same signature may safely share one cached bitmap; any change (new
/// text, task state, installed badge, logo arriving, palette, DPI or card
/// width) produces a fresh key and repaints the card.
#[allow(clippy::too_many_arguments)]
fn card_signature(
    p: &Palette,
    width: f32,
    height: f32,
    scale: f32,
    a: &App,
    text: &CardText,
    local: Option<&InstalledApp>,
    task: Option<&CardTask>,
    lift: f32,
    glow: f32,
    eased: f32,
    icon_present: bool,
) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut has = std::collections::hash_map::DefaultHasher::new();
    const TAG: u64 = 0x414C_4C53_4341_5244; // "ALLSCARD"
    TAG.hash(&mut has);
    width.to_bits().hash(&mut has);
    height.to_bits().hash(&mut has);
    scale.to_bits().hash(&mut has);
    lift.to_bits().hash(&mut has);
    glow.to_bits().hash(&mut has);
    eased.to_bits().hash(&mut has);
    icon_present.hash(&mut has);
    for c in [
        p.bg,
        p.card,
        p.text,
        p.sub,
        p.accent,
        p.accent_soft,
        p.border,
        p.danger,
        p.success,
        p.warning,
        p.subtle,
        p.on_accent,
    ] {
        c.0.to_bits().hash(&mut has);
        c.1.to_bits().hash(&mut has);
        c.2.to_bits().hash(&mut has);
        c.3.to_bits().hash(&mut has);
    }
    a.id.hash(&mut has);
    a.name.hash(&mut has);
    a.version.hash(&mut has);
    a.portable.hash(&mut has);
    a.is_store_row().hash(&mut has);
    a.logo_url().hash(&mut has);
    text.subtitle.hash(&mut has);
    text.score.hash(&mut has);
    text.price_line.hash(&mut has);
    match local {
        None => 0u8.hash(&mut has),
        Some(info) => {
            1u8.hash(&mut has);
            info.version.hash(&mut has);
            info.outdated.hash(&mut has);
            matches!(info.launch, Some(Launch::Store(_))).hash(&mut has);
            info.launch.is_some().hash(&mut has);
            if let Some(Launch::Exe(path)) = &info.launch {
                path.hash(&mut has);
            }
        }
    }
    match task {
        None => 0u8.hash(&mut has),
        Some(t) => {
            1u8.hash(&mut has);
            std::mem::discriminant(&t.state).hash(&mut has);
            t.frac.to_bits().hash(&mut has);
            t.pct.hash(&mut has);
            t.installing.hash(&mut has);
            t.note.hash(&mut has);
            t.error.hash(&mut has);
        }
    }
    has.finish()
}

/// Paint one card at `card` (absolute DIP rect). Shared by the live path and
/// the offscreen bitmap cache, so a cached card is identical to a live one
/// instead of a second implementation drifting from the first.
#[allow(clippy::too_many_arguments)]
fn paint_card(
    gfx: &mut Gfx,
    p: Palette,
    card: (f32, f32, f32, f32),
    a: &App,
    text: &CardText,
    local: Option<&InstalledApp>,
    task: Option<&CardTask>,
    hov: f32,
    glow: f32,
    eased: f32,
    button_hover: bool,
) {
    let (x0, y0, x1, y1) = card;
    let r = gfx::rect(x0, y0, x1, y1);
    gfx.vgradient(
        r,
        16.0,
        p.card.mix(p.accent_soft, 0.55 * hov),
        p.card.mix(p.bg, 0.24).mix(p.accent_soft, 0.40 * hov),
    );
    gfx.outline(
        r,
        16.0,
        p.border.mix(p.accent, (hov + glow * 0.30).min(1.0)),
        0.9 + hov + glow * 0.5,
    );
    if glow > 0.02 {
        let width = (x1 - x0 - 44.0).max(0.0) * eased;
        gfx.round(
            gfx::rect(x0 + 22.0, y0 + 2.0, x0 + 22.0 + width, y0 + 4.0),
            1.0,
            p.accent.with_alpha((glow * 0.42).min(0.42)),
        );
    }
    let icon = gfx::rect(x0 + 16.0, y0 + 16.0, x0 + 80.0, y0 + 80.0);
    let key = a.logo_url().unwrap_or("");
    if !gfx.bitmap(key, icon) {
        let (tile, ink) = monogram_colors(&p, &a.name);
        gfx.round(icon, 14.0, tile);
        let ch: String = a.name.chars().take(1).collect();
        gfx.center_text(&ch, icon, 24, true, ink);
    }
    gfx.text(&a.name, AppState::card_name_rect(card), 15, true, p.text);
    gfx.paragraph(
        &text.subtitle,
        AppState::card_desc_rect(card),
        12,
        false,
        p.sub,
        2,
    );
    gfx.fill(
        gfx::rect(x0 + 16.0, y0 + 88.0, x1 - 16.0, y0 + 89.0),
        p.border,
    );
    let meta_r = AppState::card_meta_rect(card);
    let mut cx = meta_r.left;
    if !text.score.is_empty() {
        let label = format!("★ {}", text.score);
        let cw = (gfx.measure_width(&label, 11, true) + 18.0).min(meta_r.right - meta_r.left - 8.0);
        gfx.round(
            gfx::rect(cx, meta_r.top + 1.0, cx + cw, meta_r.bottom - 1.0),
            9.0,
            p.accent_soft,
        );
        gfx.text(
            &label,
            gfx::rect(cx + 7.0, meta_r.top, cx + cw - 5.0, meta_r.bottom),
            11,
            true,
            p.accent,
        );
        cx += cw + 8.0;
    }
    gfx.text(
        &text.price_line,
        gfx::rect(cx, meta_r.top, meta_r.right, meta_r.bottom),
        11,
        false,
        p.sub,
    );
    let ir = AppState::install_rect(card);
    if let Some(task) = task {
        downloads::progress_bar(
            gfx,
            p,
            AppState::card_bar_rect(card),
            task.frac,
            if task.state == DlState::Failed {
                p.danger
            } else {
                p.accent
            },
        );
        let status = match task.state {
            DlState::Downloading => format!("{}  ·  下载中", task.pct),
            DlState::Queued => "等待下载…".into(),
            DlState::Paused => format!("{}  ·  已暂停，点击继续", task.pct),
            DlState::Done if task.note.is_some() => "已下载  ·  安全校验通过".into(),
            DlState::Done if a.portable => "已下载  ·  点击打开位置".into(),
            DlState::Done => "已下载  ·  点击安装".into(),
            DlState::Failed => task
                .error
                .as_deref()
                .filter(|e| !e.is_empty())
                .map(|e| format!("失败：{}", e))
                .unwrap_or_else(|| "下载失败，可重试".into()),
            DlState::Canceled => "已取消，可重试".into(),
        };
        gfx.text(
            &status,
            AppState::card_status_rect(card),
            11,
            false,
            if task.state == DlState::Failed {
                p.danger
            } else if task.state == DlState::Done {
                p.success
            } else {
                p.sub
            },
        );
    } else if let Some(info) = local {
        let version = if info.version.is_empty() {
            String::new()
        } else {
            format!(" {}", info.version)
        };
        let in_store = matches!(info.launch, Some(Launch::Store(_)));
        // The Store never told us the build it would install, so "已是最新"
        // would be a guess. Keep it short: the status line clips to the
        // card's third row.
        let status = if in_store {
            format!("已安装{}  ·  商店版", version)
        } else if info.outdated {
            format!("已安装{}  ·  有新版本", version)
        } else {
            format!("已安装{}  ·  已是最新", version)
        };
        gfx.text(
            &status,
            AppState::card_status_rect(card),
            11,
            false,
            if info.outdated {
                p.warning
            } else if in_store {
                p.sub
            } else {
                p.success
            },
        );
    } else {
        // A portable package is delivered as a file, not installed; saying
        // "安全下载" here would promise a step that never comes. A packaged
        // Store app is installed by the Store client itself.
        let caption = if a.portable {
            "便携包  ·  保存到下载目录"
        } else if a.is_store_row() {
            "微软商店  ·  由商店安装"
        } else {
            "官方目录  ·  安全下载"
        };
        gfx.text(caption, AppState::card_status_rect(card), 11, false, p.sub);
    }
    let busy = task.is_some_and(|t| t.installing);
    let label = if busy {
        "安装中…"
    } else {
        match task.map(|t| t.state) {
            Some(DlState::Downloading | DlState::Queued) => "暂停",
            Some(DlState::Paused) => "继续",
            Some(DlState::Done) if a.portable => "打开位置",
            Some(DlState::Done) => "安装",
            Some(DlState::Failed | DlState::Canceled) => "重试",
            None => match local {
                Some(info) if info.outdated => "更新",
                Some(info) if info.launch.is_some() => "打开",
                Some(_) => "已安装",
                None => "获取",
            },
        }
    };
    draw_button(
        gfx,
        p,
        ir,
        label,
        local.is_none_or(|x| x.outdated),
        button_hover,
        busy,
    );
}

impl AppState {
    /// Whether the row the detail page is showing is a portable package.
    pub(super) fn detail_portable(&self) -> bool {
        self.apps.get(self.detail_index).is_some_and(|a| a.portable)
    }

    pub(super) fn detail_in_store(&self) -> bool {
        self.apps
            .get(self.detail_index)
            .is_some_and(|a| a.is_store_row())
    }

    pub(super) fn cols(&self) -> usize {
        layout_columns(self.width as f32).0
    }

    pub(super) fn card_w(&self) -> f32 {
        layout_columns(self.width as f32).1
    }

    pub(super) fn card_rect(&self, i: usize) -> Option<(f32, f32, f32, f32)> {
        let cols = self.cols();
        let cw = self.card_w();
        let row = i / cols;
        let col = i % cols;
        let x = NAV_W + PAD + col as f32 * (cw + GAP);
        let y = TOP_H + HERO_H + 28.0 + row as f32 * (CARD_H + GAP) - self.scroll_px();
        let h = self.height as f32;
        if y + CARD_H < LIST_TOP || y > h - STATUS_H {
            return None;
        }
        Some((x, y, x + cw, y + CARD_H))
    }

    /// Index range of rows intersecting the content viewport, inclusive on
    /// both ends. Rendering the full catalog every frame used to run ~850
    /// `inventory.status()` scans (each a linear walk over 160 installed apps
    /// plus a fresh normalized String) just to paint ~20 visible cards. The
    /// row math mirrors `card_rect`; one extra row on each side absorbs the
    /// stagger lift and the sub-pixel scroll remainder.
    pub(super) fn visible_card_range(&self, len: usize) -> (usize, usize) {
        if len == 0 {
            return (0, 0);
        }
        let cols = self.cols().max(1);
        let step = CARD_H + GAP;
        let top = TOP_H + HERO_H + 28.0;
        let scroll = self.scroll_px();
        let h = self.height as f32;
        // First visible row: its bottom edge reaches the content top.
        let first = ((scroll - CARD_H - 12.0) / step).floor();
        // Last visible row: its top edge is above the status bar.
        let last = ((h - STATUS_H - top + scroll) / step).ceil();
        let lo = (first as i32 - 1).max(0) as usize * cols;
        let hi = (last as i32 + 1).max(0) as usize * cols;
        (lo.min(len), hi.min(len))
    }

    pub(super) fn install_rect(card: (f32, f32, f32, f32)) -> D2D_RECT_F {
        gfx::rect(card.2 - 100.0, card.3 - 46.0, card.2 - 14.0, card.3 - 14.0)
    }

    pub(super) fn card_name_rect(card: (f32, f32, f32, f32)) -> D2D_RECT_F {
        gfx::rect(card.0 + 92.0, card.1 + 12.0, card.2 - 16.0, card.1 + 38.0)
    }

    pub(super) fn card_desc_rect(card: (f32, f32, f32, f32)) -> D2D_RECT_F {
        gfx::rect(card.0 + 92.0, card.1 + 40.0, card.2 - 16.0, card.1 + 80.0)
    }

    pub(super) fn card_meta_rect(card: (f32, f32, f32, f32)) -> D2D_RECT_F {
        let ir = Self::install_rect(card);
        gfx::rect(card.0 + 16.0, card.1 + 98.0, ir.left - 14.0, card.1 + 120.0)
    }

    pub(super) fn card_bar_rect(card: (f32, f32, f32, f32)) -> D2D_RECT_F {
        let ir = Self::install_rect(card);
        gfx::rect(
            card.0 + 16.0,
            card.1 + 132.0,
            ir.left - 14.0,
            card.1 + 138.0,
        )
    }

    pub(super) fn card_status_rect(card: (f32, f32, f32, f32)) -> D2D_RECT_F {
        let ir = Self::install_rect(card);
        gfx::rect(
            card.0 + 16.0,
            card.1 + 142.0,
            ir.left - 14.0,
            card.1 + 162.0,
        )
    }

    pub(super) fn back_rect() -> D2D_RECT_F {
        gfx::rect(
            NAV_W + PAD + 16.0,
            TOP_H + 26.0,
            NAV_W + PAD + 92.0,
            TOP_H + 58.0,
        )
    }

    pub(super) fn download_rect(w: f32) -> D2D_RECT_F {
        gfx::rect(
            w - PAD - 190.0,
            TOP_H + 126.0,
            w - PAD - 24.0,
            TOP_H + 170.0,
        )
    }

    /// Own band below the progress caption — never crosses a line of text.
    pub(super) fn download_progress_rect(w: f32) -> D2D_RECT_F {
        gfx::rect(
            NAV_W + PAD + 24.0,
            TOP_H + 194.0,
            w - PAD - 24.0,
            TOP_H + 200.0,
        )
    }

    pub(super) fn detail_progress_text_rect(w: f32) -> D2D_RECT_F {
        // Full-width band *below* the primary action, so the installed-status
        // caption has room even on an 830 DIP window (0.7.0 regression: a
        // narrow right-hand column truncated "已安装 …" to an ellipsis).
        gfx::rect(
            NAV_W + PAD + 24.0,
            TOP_H + 174.0,
            w - PAD - 24.0,
            TOP_H + 192.0,
        )
    }

    pub(super) fn reinstall_rect(w: f32) -> D2D_RECT_F {
        // Same column as the main action, one band above it.
        gfx::rect(w - PAD - 190.0, TOP_H + 88.0, w - PAD - 24.0, TOP_H + 118.0)
    }

    /// Shortcut in the featured banner.
    pub(super) fn hero_dl_rect(w: f32) -> D2D_RECT_F {
        gfx::rect(w - PAD - 132.0, TOP_H + 42.0, w - PAD - 20.0, TOP_H + 76.0)
    }

    pub(super) fn search_button_rect(w: f32) -> D2D_RECT_F {
        gfx::rect(w - 204.0, 18.0, w - 124.0, 54.0)
    }

    /// Download centre icon: 40x40, vertically centred in the header.
    pub(super) fn top_dl_rect(w: f32) -> D2D_RECT_F {
        gfx::rect(w - 112.0, 16.0, w - 72.0, 56.0)
    }

    /// Update centre icon, immediately right of the download icon.
    pub(super) fn top_updates_rect(w: f32) -> D2D_RECT_F {
        gfx::rect(w - 64.0, 16.0, w - 24.0, 56.0)
    }

    /// Settings gear in the sidebar footer, right of the version label.
    pub(super) fn gear_rect(h: f32) -> D2D_RECT_F {
        let footer_top = h - STATUS_H - 40.0;
        gfx::rect(
            NAV_W - 12.0 - 28.0,
            footer_top + 6.0,
            NAV_W - 12.0,
            footer_top + 34.0,
        )
    }

    pub(super) fn detail_text_width(w: f32) -> f32 {
        (w - NAV_W - 2.0 * PAD - 10.0).max(180.0)
    }

    /// Top edge of row `i` in unscrolled list space. `nav_rect` applies the
    /// scroll offset, so the selection pill can animate in a stable coordinate
    /// system and stays glued to its row while the list scrolls.
    pub(super) fn nav_y(&self, i: usize) -> f32 {
        let mut y = TOP_H + 8.0;
        let mut prev = u8::MAX;
        for (j, n) in self.nav.iter().enumerate() {
            if n.group != prev {
                y += NAV_GROUP_GAP;
                prev = n.group;
            }
            if j == i {
                break;
            }
            y += NAV_ROW_H;
        }
        y
    }

    /// Bottom of the whole sidebar list, unscrolled. Comparing this with the
    /// pane height tells `render_nav` how far the list may scroll.
    pub(super) fn nav_content_bottom(&self) -> f32 {
        let groups: Vec<u8> = self.nav.iter().map(|n| n.group).collect();
        nav_list_bottom(&groups)
    }

    pub(super) fn nav_rect(&self, i: usize) -> D2D_RECT_F {
        let y = self.nav_y(i) - self.nav_scroll;
        gfx::rect(12.0, y, NAV_W - 12.0, y + NAV_ITEM_H)
    }

    pub(super) fn group_title(group: u8) -> &'static str {
        match group {
            0 => "发现",
            1 => "管理",
            _ => "分类",
        }
    }

    /// Call whenever the description or the local install state changes, so
    /// the cached measured layout cannot show a stale "本机状态".
    pub(crate) fn invalidate_detail_layout(&mut self) {
        self.detail_layout_cache = None;
    }

    /// Build the detail body using **measured** DirectWrite heights. The old
    /// code pre-wrapped with estimated character widths and reserved 21 px per
    /// line; when the real font wrapped differently, the extra lines painted
    /// straight over the next section heading.
    pub(super) fn detail_layout(&mut self, w: f32) -> DetailLayout {
        let key = (self.detail_index, self.detail_epoch, w.to_bits());
        if let Some((cached_key, layout)) = &self.detail_layout_cache
            && *cached_key == key
        {
            return layout.clone();
        }
        let (body, wn, info) = {
            let a = self.apps.get(self.detail_index);
            let d = self.detail_extra.as_ref();
            let body = d
                .and_then(|x| x.detail_info.as_deref())
                .map(html_to_text)
                .filter(|s| !s.trim().is_empty())
                .or_else(|| a.map(|x| x.subtitle()))
                .unwrap_or_else(|| "暂无应用简介。".into());
            let wn = d
                .and_then(|x| x.what_new.as_deref())
                .map(html_to_text)
                .unwrap_or_default();
            let mut info: Vec<(String, String)> = Vec::new();
            let version = d
                .and_then(|x| x.version.clone())
                .or_else(|| a.and_then(|x| x.version.clone()))
                .filter(|s| !s.trim().is_empty());
            if let Some(v) = version.as_ref() {
                info.push(("版本".into(), v.clone()));
            }
            let size = d
                .and_then(|x| x.size.clone())
                .or_else(|| a.and_then(|x| x.size.clone()))
                .filter(|s| !s.trim().is_empty());
            if let Some(v) = size {
                info.push(("安装包大小".into(), v));
            }
            let downloads = d
                .and_then(|x| x.downloads.clone())
                .or_else(|| a.and_then(|x| x.downloads.clone()))
                .filter(|s| !s.trim().is_empty());
            if let Some(v) = downloads {
                info.push(("安装量".into(), v));
            }
            let dev = d.map(|x| x.developer_name()).unwrap_or_default();
            if !dev.is_empty() {
                info.push(("开发者".into(), dev));
            }
            if let Some(src) = a.map(|x| x.origin().to_string()) {
                info.push(("软件源".into(), src));
            }
            let local = a.and_then(|x| self.inventory.status(&x.name, version.as_deref()));
            match local {
                Some(st) => {
                    let mut text = if st.version.is_empty() {
                        "已安装".to_string()
                    } else {
                        format!("已安装  ·  {}", st.version)
                    };
                    if st.outdated {
                        text.push_str("  ·  有新版本");
                    }
                    info.push(("本机状态".into(), text));
                }
                None => info.push(("本机状态".into(), "未安装".into())),
            }
            (body, wn, info)
        };

        let cw = Self::detail_text_width(w);
        let intro_h = self.gfx.measure_height(&body, cw, 13, false, 0);
        let whats_new_h = if wn.trim().is_empty() {
            0.0
        } else {
            self.gfx.measure_height(&wn, cw, 13, false, 0)
        };
        let total_h = 34.0
            + intro_h
            + 22.0
            + if whats_new_h > 0.0 {
                34.0 + whats_new_h + 22.0
            } else {
                0.0
            }
            + 34.0
            + info.len() as f32 * 28.0
            + 56.0;
        let layout = DetailLayout {
            intro: body,
            intro_h,
            whats_new: wn,
            whats_new_h,
            info,
            total_h,
        };
        self.detail_layout_cache = Some((key, layout.clone()));
        layout
    }

    pub(super) fn max_scroll(&mut self) -> i32 {
        let h = self.height as f32;
        match self.mode {
            Mode::Browse => {
                let cols = self.cols();
                let rows = self.apps.len().div_ceil(cols);
                let content = rows as f32 * (CARD_H + GAP);
                let visible = (h - STATUS_H - TOP_H - HERO_H - 66.0).max(0.0);
                (content - visible).max(0.0) as i32
            }
            Mode::Updates => self.update_max_scroll(),
            Mode::Downloads => self.dl_max_scroll(),
            Mode::Library => self.lib_max_scroll(),
            Mode::Settings => settings_ui::max_scroll(self, h),
            Mode::Detail => {
                let layout = self.detail_layout(self.width as f32);
                let visible = (h - STATUS_H - DETAIL_BODY_TOP).max(0.0);
                (layout.total_h - visible).max(0.0) as i32
            }
        }
    }

    /// Scrollbar geometry, shared by painting and hit testing so the thumb
    /// the user sees is exactly the thumb that responds to the mouse.
    pub(super) fn scrollbar_geometry(
        w: f32,
        h: f32,
        max: f32,
        scroll: f32,
    ) -> (D2D_RECT_F, D2D_RECT_F) {
        let top = TOP_H + 14.0;
        let track_h = (h - STATUS_H - 16.0 - top).max(20.0);
        let thumb_h = (track_h * track_h / (track_h + max)).max(32.0).min(track_h);
        let t = (scroll / max).clamp(0.0, 1.0);
        let ty = top + (track_h - thumb_h) * t;
        (
            gfx::rect(w - 14.0, top, w - 2.0, top + track_h),
            gfx::rect(w - 10.0, ty, w - 6.0, ty + thumb_h),
        )
    }

    /// A thin, always-visible scroll indicator on every scrollable page.
    pub(super) fn draw_scrollbar(&mut self, w: f32, h: f32) {
        let max = self.max_scroll();
        self.scroll_max = max;
        if max <= 0 {
            return;
        }
        let p = self.gfx.pal;
        let (_, thumb) = Self::scrollbar_geometry(w, h, max as f32, self.scroll_px());
        let active = self.hover == Some((HIT_SCROLL_BAR, 0)) || self.scroll_drag.is_some();
        self.gfx
            .round(thumb, 2.0, if active { p.accent } else { p.subtle });
    }

    // -----------------------------------------------------------------------
    // Rendering
    // -----------------------------------------------------------------------

    pub fn render(&mut self) {
        let t_frame = Instant::now();
        unsafe {
            let mut rc = RECT::default();
            if GetClientRect(self.hwnd, &mut rc).is_ok() {
                let cw = ((rc.right - rc.left).max(1)) as u32;
                let ch = ((rc.bottom - rc.top).max(1)) as u32;
                let size_changed = cw != self.gfx.phys_w || ch != self.gfx.phys_h;
                if size_changed {
                    self.gfx.resize(cw, ch);
                }
                let s = self.gfx.scale.max(0.5);
                self.width = ((cw as f32 / s) as u32).max(1);
                self.height = ((ch as f32 / s) as u32).max(1);
            }
        }
        let w = self.width as f32;
        let h = self.height as f32;
        let p = self.gfx.pal;
        // Status lines arrive from worker threads at arbitrary moments. A
        // short fade keeps the change legible without pulling the eye away
        // from the page the user is actually reading.
        if self.status != self.status_prev {
            self.status_prev = self.status.clone();
            self.status_anim.snap(0.0);
            self.status_anim.set(1.0);
            self.start_anim();
        }
        // Any page change that bypassed the explicit helpers still gets the
        // transition, so the animation can never be "forgotten" by one path.
        if self.mode != self.last_mode {
            self.last_mode = self.mode;
            self.bump_page();
        }
        self.gfx.begin();

        let t_chrome = Instant::now();
        // Content background first; the header and nav paint over it.
        self.gfx
            .fill(gfx::rect(NAV_W, TOP_H, w, h - STATUS_H), p.bg);
        self.render_header(w);
        self.render_nav(h);
        let t_content = Instant::now();

        // Everything below is clipped to the content pane, so scrolling text
        // cannot cover the header, navigation or status bar.
        self.gfx.push_clip(gfx::rect(NAV_W, TOP_H, w, h - STATUS_H));
        // Enter animations slide the new page up a few DIPs. The transform is
        // applied inside the clip so the header and status bar never move.
        let slide = (1.0 - self.page_anim.value) * self.motion_profile().slide;
        if slide > 0.2 {
            self.gfx.translate(0.0, slide);
        }
        match self.mode {
            Mode::Detail => self.render_detail(w, h),
            Mode::Updates => self.render_updates(w, h),
            Mode::Downloads => self.render_downloads(w, h),
            Mode::Library => self.render_library(w, h),
            Mode::Settings => self.render_settings(w, h),
            Mode::Browse => self.render_browse(w, h),
        }
        let sliding = slide > 0.2;
        if sliding {
            self.gfx.reset_transform();
        }
        self.draw_scrollbar(w, h);
        self.gfx.pop_clip();
        self.draw_focus_ring();
        let t_scrollbar = Instant::now();

        // Probe: how many of the cards on screen still lack their logo. Cheap
        // (one hash lookup per visible card) and only runs with the env var.
        if self.icon_probe && self.probe_window.elapsed() >= Duration::from_millis(500) {
            self.probe_window = Instant::now();
            let (lo, hi) = self.visible_card_range(self.apps.len());
            let miss = self.apps[lo..hi]
                .iter()
                .filter(|a| {
                    a.logo_url()
                        .is_some_and(|u| !self.gfx.icons.contains_key(u))
                })
                .count();
            let none = self.apps[lo..hi]
                .iter()
                .filter(|a| a.logo_url().is_none())
                .count();
            let sample: Vec<&str> = self.apps[lo..hi]
                .iter()
                .filter(|a| {
                    a.logo_url()
                        .is_some_and(|u| !self.gfx.icons.contains_key(u))
                })
                .take(3)
                .map(|a| a.name.as_str())
                .collect();
            net::log(&format!(
                "ICONVIS pos={:.0} range={}..{} vis={} miss={} nologo={} have={} which={:?}",
                self.scroll_px(),
                lo,
                hi,
                hi - lo,
                miss,
                none,
                self.gfx.icons.len(),
                sample
            ));
        }

        // Status bar: message on the left, live download progress in the
        // middle and a permanent shortcut into the download centre.
        self.gfx.vgradient(
            gfx::rect(0.0, h - STATUS_H, w, h),
            0.0,
            p.status.mix(p.panel, 0.45),
            p.status,
        );
        self.gfx.fill(
            gfx::rect(0.0, h - STATUS_H, w, h - STATUS_H + 1.0),
            p.border,
        );
        let status_w = (w - 430.0).max(160.0);
        let status = self.status.clone();
        let t = self.status_anim.value;
        let e = 1.0 - (1.0 - t) * (1.0 - t);
        let dy = (1.0 - e) * 4.0;
        self.gfx.text(
            &status,
            gfx::rect(16.0, h - STATUS_H + dy, status_w, h + dy),
            11,
            false,
            p.status.mix(p.sub, e),
        );
        self.render_status_progress(w, h);
        let sr = Self::status_dl_rect(w, h);
        let active = self.active_count();
        draw_button(
            &mut self.gfx,
            p,
            sr,
            &if active > 0 {
                format!("下载 {}", active)
            } else {
                "下载管理".into()
            },
            self.mode == Mode::Downloads,
            self.hover == Some((HIT_DL_NAV, 0)),
            false,
        );
        // Tooltip last so it sits above every page element. Positioned from
        // the live cursor, pinned inside the window so it never spills out.
        if let Some(tip) = self.tooltip_text.clone() {
            let mut pt = POINT::default();
            unsafe {
                let _ = GetCursorPos(&mut pt);
                let _ = ScreenToClient(self.hwnd, &mut pt);
            }
            let s = self.gfx.scale.max(0.5);
            let mx = pt.x as f32 / s;
            let my = pt.y as f32 / s;
            let tw = (self.gfx.measure_width(&tip, 11, false) + 20.0).min(w - 24.0);
            let x = (mx + 14.0).min(w - tw - 8.0).max(8.0);
            let y = (my + 18.0).min(h - STATUS_H - 34.0).max(8.0);
            let box_r = gfx::rect(x, y, x + tw, y + 26.0);
            self.gfx.round(box_r, 7.0, p.status.mix(p.panel, 0.92));
            self.gfx.outline(box_r, 7.0, p.border, 0.9);
            self.gfx.text(
                &tip,
                gfx::rect(x + 10.0, y + 5.0, x + tw - 10.0, y + 23.0),
                11,
                false,
                p.text,
            );
        }
        // Present also recovers from a lost D2D device. Its bitmap cache is
        // cleared by the rebuild, so re-queue logos before the next frame.
        let t_present = Instant::now();
        self.gfx.present();
        if self.frame_probe {
            let t_end = Instant::now();
            let ms = |a: Instant, b: Instant| (b - a).as_secs_f32() * 1000.0;
            let phases = [
                ms(t_frame, t_chrome),
                ms(t_chrome, t_content),
                ms(t_content, t_scrollbar),
                ms(t_scrollbar, t_present),
                ms(t_present, t_end),
            ];
            for (i, v) in phases.iter().enumerate() {
                self.cost_sum[i] += v;
                self.cost_worst[i] = self.cost_worst[i].max(*v);
            }
        }
        if self.gfx.take_device_reset() {
            self.queue_icons();
        }
    }

    pub(super) fn status_dl_rect(w: f32, h: f32) -> D2D_RECT_F {
        gfx::rect(w - 182.0, h - STATUS_H + 6.0, w - 16.0, h - 6.0)
    }

    pub(super) fn render_header(&mut self, w: f32) {
        let p = self.gfx.pal;
        // A very faint vertical tint plus a hairline: enough depth that the
        // header separates from the content without becoming a heavy toolbar.
        self.gfx.vgradient(
            gfx::rect(0.0, 0.0, w, TOP_H),
            0.0,
            p.panel.mix(Color(1.0, 1.0, 1.0, 1.0), 0.05),
            p.panel.mix(p.bg, 0.45),
        );
        self.gfx
            .fill(gfx::rect(0.0, TOP_H - 1.0, w, TOP_H), p.border);
        let m = self.motion_profile();
        if m.glow > 0.0 {
            let t = self.entry_anim.value;
            let pulse = (t * (1.0 - t) * 4.0).max(0.0);
            if pulse > 0.01 {
                let travel = (w - 220.0).max(0.0) * t;
                self.gfx.vgradient(
                    gfx::rect(travel + 30.0, TOP_H - 5.0, travel + 250.0, TOP_H - 1.0),
                    2.0,
                    p.accent.with_alpha(0.0),
                    p.accent.with_alpha((0.32 * pulse * m.glow).min(0.32)),
                );
            }
        }

        // The real application icon, decoded once from the same PNG the
        // installer uses. It already carries its own rounded corners and a
        // transparent margin, so no synthetic rounded rect and — crucially —
        // no drop shadow: three stacked translucent bands read as a grey
        // square frame around the logo rather than as depth.
        let logo = gfx::rect(18.0, 16.0, 58.0, 56.0);
        if !self.gfx.bitmap(BRAND_LOGO, logo) && !self.brand_icon_failed {
            match self.gfx.decode_icon(BRAND_ICON_PNG) {
                Some(bmp) => {
                    self.gfx.put_icon(BRAND_LOGO.into(), bmp);
                    self.gfx.bitmap(BRAND_LOGO, logo);
                }
                None => self.brand_icon_failed = true,
            }
        }
        self.gfx.text(
            "AllStore",
            gfx::rect(68.0, 12.0, 240.0, 38.0),
            17,
            true,
            p.text,
        );
        self.gfx.text(
            "发现 · 获取 · 更新",
            gfx::rect(68.0, 36.0, 240.0, 58.0),
            10,
            false,
            p.sub,
        );

        let sr = self.search_box_rect();
        // A well, not a raised card: the search field is the one control that
        // should read as cut into the header rather than floating on it.
        self.gfx.round(sr, 9.0, p.well);
        self.gfx.outline(
            sr,
            9.0,
            if self.focus_search {
                p.accent
            } else {
                p.border
            },
            if self.focus_search { 1.5 } else { 1.0 },
        );
        let text_r = gfx::rect(sr.left + 14.0, 19.0, sr.right - 12.0, 53.0);
        let shown = self.search_text();
        if self.search.is_empty() {
            // Placeholder only while unfocused; a focused empty field shows a
            // real caret at the left edge instead of "placeholder + caret".
            if !self.focus_search {
                self.gfx
                    .text("搜索店内应用  ·  Ctrl+F", text_r, 13, false, p.sub);
            }
        } else {
            if self.search_select_all {
                let tw = self.gfx.measure_width(&shown, 13, false);
                self.gfx.fill(
                    gfx::rect(
                        sr.left + 14.0,
                        23.0,
                        (sr.left + 14.0 + tw).min(sr.right - 10.0),
                        48.0,
                    ),
                    p.accent_soft,
                );
            }
            self.gfx.text(&shown, text_r, 13, false, p.text);
        }
        if self.focus_search && self.caret_on {
            let at = self.search_caret.min(self.search.len());
            let prefix = String::from_utf16_lossy(&self.search[..at]);
            let cx = sr.left + 14.0 + self.gfx.measure_width(&prefix, 13, false);
            let cx = cx.min(sr.right - 8.0).max(sr.left + 14.0);
            self.gfx.fill(gfx::rect(cx, 22.0, cx + 1.4, 46.0), p.accent);
        }
        let br = Self::search_button_rect(w);
        draw_button(
            &mut self.gfx,
            p,
            br,
            "搜索",
            true,
            self.hover == Some((HIT_SEARCH_BTN, 0)),
            false,
        );

        // Utility icons: downloads and updates used to occupy two rows of the
        // navigation list. As header icons they stay one click away from every
        // page, and their badges show progress at a glance.
        let icons = [
            (
                Self::top_dl_rect(w),
                '\u{E896}',
                self.active_count(),
                HIT_TOP_DL,
                self.mode == Mode::Downloads,
            ),
            (
                Self::top_updates_rect(w),
                '\u{E895}',
                self.updates.len(),
                HIT_TOP_UPDATES,
                self.mode == Mode::Updates,
            ),
        ];
        for (r, glyph, count, hit, active) in icons {
            let amt = self.hover_amt(hit, 0);
            if active {
                self.gfx.round(r, 20.0, p.accent_soft);
            } else if amt > 0.01 {
                self.gfx.round(r, 20.0, p.hover.with_alpha(amt));
            }
            self.gfx
                .icon(glyph, r, 17, if active { p.accent } else { p.text });
            if count > 0 {
                let label = if count > 99 {
                    "99+".to_string()
                } else {
                    count.to_string()
                };
                let bw = if count > 99 { 26.0 } else { 18.0 };
                let badge = gfx::rect(r.right + 2.0 - bw, r.top - 2.0, r.right + 2.0, r.top + 16.0);
                self.gfx.round(badge, 9.0, p.accent);
                self.gfx.center_text(&label, badge, 9, true, p.on_accent);
            }
        }
    }

    pub(super) fn render_nav(&mut self, h: f32) {
        let p = self.gfx.pal;
        self.gfx.vgradient(
            gfx::rect(0.0, TOP_H, NAV_W, h - STATUS_H),
            0.0,
            p.sidebar,
            p.sidebar.mix(p.bg, 0.22),
        );
        self.gfx
            .fill(gfx::rect(NAV_W - 1.0, TOP_H, NAV_W, h - STATUS_H), p.border);
        // Reserve the footer band: without this the last category row was
        // drawn straight through the version label on short windows.
        let footer_top = h - STATUS_H - 40.0;
        // Taller rows mean the category list can outgrow the pane. It then
        // scrolls inside the sidebar instead of silently dropping rows.
        let content = self.nav_content_bottom();
        self.nav_scroll_max = (content - footer_top).max(0.0);
        self.nav_scroll = self.nav_scroll.clamp(0.0, self.nav_scroll_max);
        self.nav_scroll_target = self.nav_scroll_target.clamp(0.0, self.nav_scroll_max);
        self.gfx.push_clip(gfx::rect(0.0, TOP_H, NAV_W, footer_top));
        // Read rows by index instead of cloning every label into four
        // temporary vectors on each animation frame.
        // Utility pages are not part of the list any more, so no row may stay
        // highlighted while one of them is open.
        let utility = matches!(self.mode, Mode::Updates | Mode::Downloads | Mode::Settings);
        // The selection pill is one object that slides between rows instead of
        // a background that teleports — the single most noticeable motion cue
        // in a sidebar, and it fades out when a utility page takes over.
        let vis = self.nav_pill_vis.value.clamp(0.0, 1.0);
        if vis > 0.01 && !utility {
            let py = self.nav_pill.value - self.nav_scroll;
            let pill = gfx::rect(12.0, py, NAV_W - 12.0, py + NAV_ITEM_H);
            self.gfx.round(pill, 10.0, p.accent_soft.with_alpha(vis));
            self.gfx.round(
                gfx::rect(12.0, py + 10.0, 15.0, py + NAV_ITEM_H - 10.0),
                1.5,
                p.accent.with_alpha(vis),
            );
        }
        let mut prev_group = u8::MAX;
        for i in 0..self.nav.len() {
            let r = self.nav_rect(i);
            if r.top > footer_top {
                break;
            }
            let group = self.nav[i].group;
            if group != prev_group {
                prev_group = group;
                self.gfx.text(
                    Self::group_title(group),
                    gfx::rect(22.0, r.top - 24.0, NAV_W - 16.0, r.top - 6.0),
                    10,
                    true,
                    p.sub,
                );
            }
            if r.bottom < TOP_H {
                continue;
            }
            let active = i == self.active_nav && !utility;
            let amt = self.hover_amt(HIT_NAV, i);
            if !active && amt > 0.01 {
                self.gfx.round(r, 10.0, p.hover.with_alpha(amt));
            }
            let hot = active && vis > 0.5;
            // 16 px glyph box, optically centred against the label baseline.
            let icon_box = gfx::rect(
                22.0,
                r.top + (NAV_ITEM_H - 18.0) * 0.5,
                38.0,
                r.top + (NAV_ITEM_H + 18.0) * 0.5,
            );
            self.gfx.icon(
                self.nav[i].glyph,
                icon_box,
                15,
                if hot {
                    p.accent
                } else {
                    p.sub.mix(p.text, amt)
                },
            );
            self.gfx.text(
                &self.nav[i].label,
                gfx::rect(48.0, r.top, r.right - 10.0, r.bottom),
                13,
                true,
                if hot { p.accent } else { p.text },
            );
        }
        self.gfx.pop_clip();
        // Thin thumb so a scrolled list is obvious without a full scrollbar.
        if self.nav_scroll_max > 0.5 {
            let track_top = TOP_H + 8.0;
            let track_h = (footer_top - 8.0 - track_top).max(1.0);
            let total = (content - TOP_H).max(1.0);
            // `track_h` shrinks with the window; clamping to a 24 px minimum
            // would panic on a very short one (min > max).
            let thumb_h = (track_h * track_h / total).clamp(track_h.min(24.0), track_h);
            let ty = track_top + (track_h - thumb_h) * (self.nav_scroll / self.nav_scroll_max);
            self.gfx.round(
                gfx::rect(NAV_W - 5.0, ty, NAV_W - 2.0, ty + thumb_h),
                1.5,
                p.sub.with_alpha(0.45),
            );
        }
        self.gfx.fill(
            gfx::rect(12.0, footer_top, NAV_W - 12.0, footer_top + 1.0),
            p.border,
        );
        // Settings lives here as a gear: it is a utility, not a catalog section,
        // so it no longer takes a full navigation row.
        let gear = Self::gear_rect(h);
        if self.mode == Mode::Settings {
            self.gfx.round(gear, 8.0, p.accent_soft);
        } else if self.hover_amt(HIT_SET_GEAR, 0) > 0.01 {
            let amt = self.hover_amt(HIT_SET_GEAR, 0);
            self.gfx.round(gear, 8.0, p.hover.with_alpha(amt));
        }
        self.gfx.icon(
            '\u{E713}',
            gear,
            15,
            if self.mode == Mode::Settings {
                p.accent
            } else {
                p.text
            },
        );
        let version = format!("AllStore v{}", env!("CARGO_PKG_VERSION"));
        self.gfx.text(
            &version,
            gfx::rect(20.0, footer_top + 4.0, NAV_W - 46.0, h - STATUS_H - 6.0),
            10,
            false,
            p.sub,
        );
    }

    pub(super) fn retry_catalog_rect(card: D2D_RECT_F) -> D2D_RECT_F {
        gfx::rect(
            card.left + 28.0,
            card.top + 110.0,
            card.left + 116.0,
            card.top + 146.0,
        )
    }

    pub(super) fn render_browse(&mut self, w: f32, h: f32) {
        let p = self.gfx.pal;
        let title = if self.loading && self.apps.is_empty() {
            "正在连接应用目录…".to_string()
        } else {
            self.list_title.clone()
        };

        // Featured banner — the store-like landing area, with a shortcut to
        // the download centre so progress is never more than one click away.
        let hero = gfx::rect(NAV_W + PAD, TOP_H + 14.0, w - PAD, TOP_H + 14.0 + HERO_H);
        if hero.right > hero.left + 200.0 {
            self.gfx.vgradient(
                hero,
                16.0,
                p.accent_soft.mix(p.accent, 0.18),
                p.accent_soft.mix(p.card, 0.20),
            );
            self.gfx.outline(hero, 16.0, p.accent.with_alpha(0.20), 1.0);
            // Decorative depth rings, kept inside the card so nothing leaks
            // over the rounded corners.
            self.gfx.round(
                gfx::rect(
                    hero.right - 96.0,
                    hero.top + 2.0,
                    hero.right - 12.0,
                    hero.top + 86.0,
                ),
                42.0,
                p.accent.with_alpha(0.055),
            );
            self.gfx.round(
                gfx::rect(
                    hero.right - 52.0,
                    hero.top + 46.0,
                    hero.right - 12.0,
                    hero.top + 86.0,
                ),
                20.0,
                p.accent.with_alpha(0.07),
            );
            // Three non-overlapping columns: title/subtitle | stats | action.
            let btn = Self::hero_dl_rect(w);
            let stat_right = btn.left - 20.0;
            // Wide enough for "736 款应用 · 12 个分类 · 7 个可更新" on one line.
            let stat_left = stat_right - 236.0;
            let text_right = stat_left - 16.0;
            self.gfx.text(
                &title,
                gfx::rect(
                    hero.left + 24.0,
                    hero.top + 12.0,
                    text_right,
                    hero.top + 48.0,
                ),
                19,
                true,
                p.text,
            );
            // Source chips replace the old static tagline: they show where the
            // catalog comes from and double as a one-click filter.
            let chips = self.source_chip_rects(w);
            let filter = self.source_filter.clone();
            for (i, (r, src)) in chips.iter().enumerate() {
                let active = *src == filter;
                let label = chip_label(&self.sources, &self.source_counts, i);
                let amt = self.hover_amt(HIT_SOURCE, i);
                if active {
                    self.gfx.vgradient(
                        *r,
                        9.0,
                        p.accent.mix(Color(1.0, 1.0, 1.0, 1.0), 0.12),
                        p.accent,
                    );
                } else {
                    self.gfx.round(*r, 9.0, p.card.mix(p.bg, amt * 0.5));
                    self.gfx
                        .outline(*r, 9.0, p.border.mix(p.accent, amt), 0.8 + amt * 0.6);
                }
                self.gfx.center_text(
                    &label,
                    *r,
                    11,
                    true,
                    if active { p.on_accent } else { p.text },
                );
            }
            if chips.is_empty() {
                self.gfx.text(
                    "多个来源",
                    gfx::rect(
                        hero.left + 24.0,
                        hero.top + 48.0,
                        text_right,
                        hero.top + 74.0,
                    ),
                    11,
                    false,
                    p.sub,
                );
            }
            // One stats line in the title band: the bottom band belongs to the
            // source chips, which need the width far more than the numbers do.
            self.gfx.text(
                &format!(
                    "{} 款应用  ·  {} 个分类  ·  {} 个可更新",
                    self.apps.len(),
                    self.nav.len().saturating_sub(3),
                    self.updates.len()
                ),
                gfx::rect(stat_left, hero.top + 14.0, stat_right, hero.top + 40.0),
                12,
                false,
                p.sub,
            );
            draw_button(
                &mut self.gfx,
                p,
                btn,
                "下载管理",
                false,
                self.hover == Some((HIT_DL_NAV, 0)),
                false,
            );
        }

        // Resolve task states up front: rendering needs &mut gfx while the
        // task list is borrowed immutably. Only the visible rows are queried;
        // the installed-state match already happened in `card_local`, so a
        // paint no longer normalizes a name per card.
        let (lo, hi) = self.visible_card_range(self.apps.len());
        let width = hi.saturating_sub(lo);
        let mut tasks: Vec<Option<CardTask>> = vec![None; width];
        for (i, a) in self.apps.iter().enumerate().take(hi).skip(lo) {
            let slot = i - lo;
            tasks[slot] = self.task_for(&a.name).map(|t| CardTask {
                state: t.state,
                frac: t.frac(),
                pct: t.percent(),
                installing: t.installing,
                note: t.note.clone(),
                error: t.error.clone(),
            });
        }
        let task_at = |i: usize| -> Option<&CardTask> {
            tasks.get(i.checked_sub(lo)?).and_then(|x| x.as_ref())
        };
        let local_at =
            |i: usize| -> Option<&InstalledApp> { self.card_local.get(i).and_then(|x| x.as_ref()) };

        // The banner above the grid is fixed, so the grid is clipped to its own
        // band. Without this a card scrolled up *over* the banner and was then
        // removed in one go as soon as its bottom edge cleared it — the list
        // looked like it jumped a whole card at a time instead of sliding.
        self.gfx
            .push_clip(gfx::rect(NAV_W, LIST_TOP, w, h - STATUS_H));

        // Cold start with no cache: paint a few skeleton cards so the window
        // reads as "loading" instead of an empty store. The shimmer follows
        // the same 500 ms timer as the caret, so it animates without a busy
        // loop of its own.
        if self.loading && self.apps.is_empty() {
            let phase = if self.caret_on { 0.62 } else { 0.45 };
            for i in 0..6 {
                let Some(c) = self.card_rect(i) else {
                    break;
                };
                let r = gfx::rect(c.0, c.1, c.2, c.3);
                self.gfx
                    .round(r, 16.0, p.card.mix(p.accent_soft, phase * 0.5));
                let icon = gfx::rect(c.0 + 16.0, c.1 + 16.0, c.0 + 80.0, c.1 + 80.0);
                self.gfx.round(icon, 14.0, p.accent_soft.mix(p.border, 0.4));
                // Two grey bars stand in for the title / meta lines.
                self.gfx.round(
                    gfx::rect(c.0 + 92.0, c.1 + 22.0, c.2 - 20.0, c.1 + 40.0),
                    8.0,
                    p.accent_soft.mix(p.border, 0.3),
                );
                self.gfx.round(
                    gfx::rect(c.0 + 92.0, c.1 + 50.0, c.2 - 72.0, c.1 + 64.0),
                    7.0,
                    p.accent_soft.mix(p.border, 0.55),
                );
            }
            self.gfx.pop_clip();
            return;
        }

        let scale = self.gfx.scale;
        let anim_settled = self.entry_anim.value >= 1.0;
        // Card tiles are built inside a fixed per-frame budget: while a scroll
        // is live that budget is thin so the frame keeps its 240 Hz deadline,
        // and after the scroll settles the pacer stays alive until the rest of
        // the visible tiles have been rasterised.
        //
        // Tiles that are cached (or were just built) are blitted in a second
        // pass, after the atlas batch has been closed; cards that need the
        // live painter (hover, entry motion, downloads, or steady misses over
        // budget) are painted last so they stay on top of their neighbours.
        let scrolling = self.scroll_curve.is_some();
        let warm_start = Instant::now();
        let warm_budget = if scrolling {
            Duration::from_micros(1000)
        } else {
            Duration::from_micros(2200)
        };
        let mut warm_pending = false;
        let mut blits: Vec<(u64, D2D_RECT_F)> = Vec::with_capacity(width);
        let mut live: Vec<LiveCard> = Vec::new();
        for (i, a) in self.apps.iter().enumerate().take(hi).skip(lo) {
            let Some(card) = self.card_rect(i) else {
                continue;
            };
            // Hovering the card or its action both lift the whole tile, the
            // way every current Windows store does. Depth comes from the lift
            // and the accent tint — no shadow: the old three-band fake was
            // what kept reading as a grey rectangle behind every card.
            let hov = self
                .hover_amt(HIT_CARD, i)
                .max(self.hover_amt(HIT_INSTALL, i));
            // Cards rise in a short wave when a page opens. The delay is
            // capped so even the last visible row settles within ~400 ms.
            let m = self.motion_profile();
            let delay = (i as f32 * m.stagger).min(m.stagger * 12.0);
            let t = (self.entry_anim.value - delay).clamp(0.0, 1.0);
            let eased = 1.0 - (1.0 - t) * (1.0 - t);
            let lift = m.hover_lift * hov - (1.0 - eased) * m.entry_drop;
            // A short highlight travels across each card as it enters; it is
            // derived from the existing stagger progress, so it costs no extra
            // animation clock and stops completely once the page settles.
            let glow = (eased * (1.0 - eased) * 4.0).max(0.0) * m.glow;
            let (x0, y0, x1, y1) = (card.0, card.1 - lift, card.2, card.3 - lift);
            let card = (x0, y0, x1, y1);
            let text = &self.card_texts[i];
            let local = local_at(i);
            let task = task_at(i);
            let button_hover = self.hover == Some((HIT_INSTALL, i));
            // A steady card looks identical from frame to frame, so scrolling
            // blits one cached tile instead of rebuilding a dozen glyph runs
            // and shapes. Hovered, animating and actively downloading cards
            // change every frame and keep the live path.
            let steady = hov <= 0.001
                && anim_settled
                && !button_hover
                && task.is_none_or(|t| t.state != DlState::Downloading);
            if steady {
                let icon_present = a.logo_url().is_some_and(|u| self.gfx.icons.contains_key(u));
                let key = card_signature(
                    &p,
                    x1 - x0,
                    CARD_H,
                    scale,
                    a,
                    text,
                    local,
                    task,
                    lift,
                    glow,
                    eased,
                    icon_present,
                );
                // Two DIPs of transparent margin keep the border stroke and
                // glow from being clipped at the bitmap edge.
                const PAD: f32 = 2.0;
                let dest = gfx::rect(x0 - PAD, y0 - PAD, x1 + PAD, y1 + PAD);
                if self.gfx.card_cached(key) {
                    blits.push((key, dest));
                    continue;
                }
                // Missing tile: rasterise it into the atlas while this frame's
                // warming budget lasts. Once the budget is spent, the live
                // painter draws the rest of this frame directly; outside a
                // scroll the pacer keeps running until every visible tile is
                // warm.
                if warm_start.elapsed() >= warm_budget {
                    warm_pending = !scrolling;
                } else {
                    let cw = x1 - x0;
                    let rendered = {
                        let gfx = &mut self.gfx;
                        gfx.render_card_bitmap(key, cw + PAD * 2.0, CARD_H + PAD * 2.0, |g| {
                            paint_card(
                                g,
                                p,
                                (PAD, PAD, PAD + cw, PAD + CARD_H),
                                a,
                                text,
                                local,
                                task,
                                0.0,
                                glow,
                                eased,
                                false,
                            );
                        })
                    };
                    if rendered {
                        blits.push((key, dest));
                        continue;
                    }
                }
            }
            live.push(LiveCard {
                i,
                card,
                hov,
                glow,
                eased,
                button_hover,
            });
        }
        self.card_warm = warm_pending;
        self.gfx.end_card_batch();
        for (key, dest) in blits {
            self.gfx.card_bitmap(key, dest);
        }
        for item in live {
            let i = item.i;
            paint_card(
                &mut self.gfx,
                p,
                item.card,
                &self.apps[i],
                &self.card_texts[i],
                local_at(i),
                task_at(i),
                item.hov,
                item.glow,
                item.eased,
                item.button_hover,
            );
        }
        self.gfx.pop_clip();
        if self.apps.is_empty() && !self.loading {
            let failed = self.load_error.is_some();
            let card = gfx::rect(
                NAV_W + PAD,
                TOP_H + HERO_H + 40.0,
                w - PAD,
                TOP_H + HERO_H + if failed { 212.0 } else { 168.0 },
            );
            self.gfx.round(card, 16.0, p.accent_soft);
            self.gfx.outline(card, 16.0, p.border, 0.8);
            self.gfx.text(
                if failed {
                    "加载失败"
                } else {
                    "没有找到应用"
                },
                gfx::rect(
                    card.left + 28.0,
                    card.top + 24.0,
                    card.right - 28.0,
                    card.top + 62.0,
                ),
                17,
                true,
                p.text,
            );
            let note = if let Some(e) = &self.load_error {
                format!("{}  ·  检查网络后重试", e)
            } else {
                "换个关键词试试，或从左侧选择一个分类".to_string()
            };
            self.gfx.text(
                &note,
                gfx::rect(
                    card.left + 28.0,
                    card.top + 64.0,
                    card.right - 28.0,
                    card.top + 96.0,
                ),
                12,
                false,
                p.sub,
            );
            if failed {
                let r = Self::retry_catalog_rect(card);
                draw_button(
                    &mut self.gfx,
                    p,
                    r,
                    "重试",
                    true,
                    self.hover == Some((HIT_RETRY_CATALOG, 0)),
                    false,
                );
            }
        }
    }

    pub(super) fn render_detail(&mut self, w: f32, _h: f32) {
        let p = self.gfx.pal;
        let Some(a) = self.apps.get(self.detail_index).cloned() else {
            return;
        };
        let d = self.detail_extra.clone();
        let task = self
            .task_for(&a.name)
            .map(|t| (t.state, t.frac(), t.percent()));
        let shop_version = d
            .as_ref()
            .and_then(|x| x.version.clone())
            .or_else(|| a.version.clone());
        let local = self.inventory.status(&a.name, shop_version.as_deref());

        // Hero card: big icon, identity, metadata and one prominent action.
        let hero = gfx::rect(NAV_W + PAD, DETAIL_HERO_TOP, w - PAD, DETAIL_HERO_BOTTOM);
        self.gfx.vgradient(
            hero,
            18.0,
            p.accent_soft.mix(p.accent, 0.16),
            p.accent_soft.mix(p.card, 0.20),
        );
        self.gfx.outline(hero, 18.0, p.accent.with_alpha(0.18), 1.0);
        draw_button(
            &mut self.gfx,
            p,
            Self::back_rect(),
            "返回",
            false,
            self.hover == Some((HIT_BACK, 0)),
            false,
        );

        let icon = gfx::rect(
            hero.left + 24.0,
            hero.top + 54.0,
            hero.left + 120.0,
            hero.top + 150.0,
        );
        let key = a.logo_url().unwrap_or("");
        if !self.gfx.bitmap(key, icon) {
            self.gfx.vgradient(
                icon,
                20.0,
                p.accent_soft.mix(Color(1.0, 1.0, 1.0, 1.0), 0.12),
                p.accent_soft,
            );
            let ch: String = a.name.chars().take(1).collect();
            self.gfx.center_text(&ch, icon, 44, true, p.accent);
        }

        let tx = hero.left + 140.0;
        let right = w - PAD - 214.0;
        self.gfx.text(
            &a.name,
            gfx::rect(tx, hero.top + 48.0, right, hero.top + 88.0),
            24,
            true,
            p.text,
        );
        let mut meta: Vec<String> = Vec::new();
        if let Some(v) = d
            .as_ref()
            .and_then(|x| x.version.clone())
            .or_else(|| a.version.clone())
            .filter(|s| !s.trim().is_empty())
        {
            meta.push(format!("版本 {}", v));
        }
        let m = a.meta();
        if !m.is_empty() {
            meta.push(m);
        }
        self.gfx.text(
            &meta.join("  ·  "),
            gfx::rect(tx, hero.top + 92.0, right, hero.top + 114.0),
            12,
            false,
            p.sub,
        );
        let score = d
            .as_ref()
            .map(|x| x.score_text())
            .unwrap_or_else(|| a.score_text());
        let dev = d.as_ref().map(|x| x.developer_name()).unwrap_or_default();
        let mut secondary = Vec::new();
        if !score.is_empty() {
            secondary.push(format!("★ {} 分", score));
        }
        if !dev.is_empty() {
            secondary.push(dev);
        }
        secondary.push("免费".into());
        self.gfx.text(
            &secondary.join("  ·  "),
            gfx::rect(tx, hero.top + 118.0, right, hero.top + 140.0),
            12,
            false,
            p.sub,
        );
        // Trust badge: what was actually proven about this package. After a
        // download the recorded outcome wins (a signature check is stronger
        // than a catalog digest); before that it reflects the row metadata.
        let trust = self
            .task_for(&a.name)
            .filter(|t| t.state == DlState::Done)
            .and_then(|t| t.verified)
            .unwrap_or_else(|| crate::trust::of_app(&a));
        let badge_label = trust.label();
        let bw = (self.gfx.measure_width(badge_label, 11, true) + 20.0).min(right - tx);
        let br = gfx::rect(tx, hero.top + 148.0, tx + bw, hero.top + 174.0);
        let (tbg, tfg) = match trust {
            crate::trust::Trust::Link => (p.subtle, p.sub),
            _ => (p.accent_soft, p.accent),
        };
        self.gfx.round(br, 9.0, tbg);
        self.gfx.text(
            badge_label,
            gfx::rect(br.left + 10.0, br.top, br.right - 6.0, br.bottom),
            11,
            true,
            tfg,
        );

        let hint = Self::detail_progress_text_rect(w);
        if let Some((state, _frac, pct)) = &task {
            let signature_note = self
                .apps
                .get(self.detail_index)
                .and_then(|a| self.task_for(&a.name))
                .and_then(|t| t.note.as_deref());
            let caption = if *state == DlState::Done && signature_note.is_some() {
                "已下载  ·  安全校验通过".to_string()
            } else if *state == DlState::Done && self.detail_portable() {
                "已下载  ·  便携包，点击右侧打开所在文件夹".to_string()
            } else if *state == DlState::Done {
                "已下载  ·  点击「安装」运行安装包".to_string()
            } else {
                format!("{}  ·  进度已同步到下载管理", pct)
            };
            self.gfx.text(
                &caption,
                hint,
                11,
                false,
                if *state == DlState::Failed {
                    p.danger
                } else {
                    p.accent
                },
            );
        } else if let Some(info) = &local {
            let v = if info.version.is_empty() {
                String::new()
            } else {
                format!(" {}", info.version)
            };
            let text = if matches!(info.launch, Some(Launch::Store(_))) {
                format!("本机已安装{}  ·  微软商店应用，可直接打开", v)
            } else if info.outdated {
                format!("本机已安装{}  ·  有新版本，点击右侧下载新版", v)
            } else {
                format!("本机已安装{}  ·  已是最新", v)
            };
            self.gfx.text(
                &text,
                hint,
                11,
                false,
                if info.outdated {
                    p.warning
                } else if matches!(info.launch, Some(Launch::Store(_))) {
                    p.sub
                } else {
                    p.success
                },
            );
        } else if self.detail_in_store() {
            self.gfx.text(
                "由微软商店安装  ·  装好后这里会自动变成「打开」",
                hint,
                11,
                false,
                p.sub,
            );
        } else {
            self.gfx
                .text("获取后保存到下载目录", hint, 11, false, p.sub);
        }
        let label = match task.as_ref().map(|t| t.0) {
            Some(DlState::Downloading | DlState::Queued) => "暂停",
            Some(DlState::Paused) => "继续下载",
            Some(DlState::Done) if self.detail_portable() => "打开位置",
            Some(DlState::Done) => "安装",
            Some(DlState::Failed | DlState::Canceled) => "重试",
            None => match &local {
                Some(info) if info.outdated => "获取新版",
                Some(info) if info.launch.is_some() => "打开",
                Some(_) => "已安装",
                None => "获取",
            },
        };
        draw_button(
            &mut self.gfx,
            p,
            Self::download_rect(w),
            label,
            task.is_some() || local.as_ref().is_none_or(|x| x.outdated),
            self.hover == Some((HIT_DOWNLOAD, 0)),
            false,
        );
        if local.is_some() && !self.detail_in_store() {
            // Installed apps keep an explicit way to fetch the package again
            // (repair, offline installer, another machine) without pretending
            // the app is not installed. A Store app has no package we may
            // fetch, so the button would be a lie.
            draw_button(
                &mut self.gfx,
                p,
                Self::reinstall_rect(w),
                "重新下载安装包",
                false,
                self.hover == Some((HIT_REINSTALL, 0)),
                false,
            );
        }
        if let Some((state, frac, _pct)) = task {
            downloads::progress_bar(
                &mut self.gfx,
                p,
                Self::download_progress_rect(w),
                frac,
                if state == DlState::Failed {
                    p.danger
                } else {
                    p.accent
                },
            );
        }
        self.gfx.fill(
            gfx::rect(
                NAV_W + PAD,
                DETAIL_DIVIDER_Y,
                w - PAD,
                DETAIL_DIVIDER_Y + 1.0,
            ),
            p.border,
        );

        // Scrolling body: heights come from the same measured layouts that are
        // drawn, so a long description pushes the following sections down
        // instead of painting on top of them.
        let layout = self.detail_layout(w);
        let x0 = NAV_W + PAD;
        let cw = Self::detail_text_width(w);
        let x1 = x0 + cw;
        let mut y = DETAIL_BODY_TOP - self.scroll_px();

        self.section_title("应用简介", x0, y, x1);
        y += 34.0;
        let intro_r = gfx::rect(x0, y, x1, y + layout.intro_h + 2.0);
        self.gfx
            .paragraph(&layout.intro, intro_r, 13, false, p.text, 0);
        y += layout.intro_h + 22.0;

        if layout.whats_new_h > 0.0 {
            self.section_title("本次更新", x0, y, x1);
            y += 34.0;
            let wn_r = gfx::rect(x0, y, x1, y + layout.whats_new_h + 2.0);
            self.gfx
                .paragraph(&layout.whats_new, wn_r, 13, false, p.sub, 0);
            y += layout.whats_new_h + 22.0;
        }

        if !layout.info.is_empty() {
            self.section_title("应用信息", x0, y, x1);
            y += 34.0;
            for (k, v) in &layout.info {
                self.gfx
                    .text(k, gfx::rect(x0, y, x0 + 110.0, y + 26.0), 12, false, p.sub);
                self.gfx
                    .text(v, gfx::rect(x0 + 120.0, y, x1, y + 26.0), 12, false, p.text);
                self.gfx
                    .fill(gfx::rect(x0, y + 26.0, x1, y + 27.0), p.border);
                y += 28.0;
            }
        }
    }

    pub(super) fn section_title(&mut self, label: &str, x0: f32, y: f32, x1: f32) {
        let p = self.gfx.pal;
        self.gfx
            .round(gfx::rect(x0, y + 3.0, x0 + 3.0, y + 21.0), 1.5, p.accent);
        self.gfx.text(
            label,
            gfx::rect(x0 + 14.0, y, x1, y + 26.0),
            15,
            true,
            p.text,
        );
    }
}
