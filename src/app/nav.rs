//! Sidebar navigation, scrolling, theming and page-level actions.

use super::*;

impl AppState {
    /// How strongly the given control is hovered right now (0..1).
    pub(crate) fn hover_amt(&self, hit: u8, idx: usize) -> f32 {
        if self.hover == Some((hit, idx)) {
            self.hover_anim.value
        } else {
            0.0
        }
    }

    /// Effective animation recipe. System reduced-motion always wins.
    pub(crate) fn motion_profile(&self) -> MotionProfile {
        let style = if self.system_reduced {
            source::MotionStyle::Reduced
        } else {
            self.settings.motion
        };
        MotionProfile::for_style(style)
    }

    /// Sidebar rows are only highlighted while a catalog page is open.
    pub(super) fn pill_visible(&self) -> bool {
        !matches!(self.mode, Mode::Updates | Mode::Downloads | Mode::Settings)
    }

    /// Play the content slide and staggered card entry. Both restart from
    /// zero so a fast double navigation never accumulates stale progress.
    pub(crate) fn bump_page(&mut self) {
        // A new page has new geometry; an old index would land on an unrelated
        // control (or nothing) on the first Tab.
        self.focus = None;
        self.focus_visible = false;
        self.page_anim.snap(0.0);
        self.page_anim.set(1.0);
        self.entry_anim.snap(0.0);
        self.entry_anim.set(1.0);
        self.start_anim();
    }

    /// Reset the scroll position together with its eased target. Every page
    /// change goes through here so an old wheel delta cannot drag the new
    /// page somewhere the user never scrolled to.
    pub(super) fn set_scroll(&mut self, v: i32) {
        if self.scroll_trace {
            let max = self.max_scroll();
            net::log(&format!(
                "SETSCROLL {} from={:.1} max={}",
                v, self.scroll_frac, max
            ));
        }
        self.scroll = v;
        self.scroll_frac = v as f32;
        self.scroll_target = v as f32;
        // The hand (a scrollbar drag) or a page change owns the offset now; a
        // curve left running would drag it back toward an older target.
        self.scroll_curve = None;
        self.nav_glide = None;
    }

    pub(super) fn mode_slot(m: Mode) -> usize {
        match m {
            Mode::Browse => 0,
            Mode::Detail => 1,
            Mode::Updates => 2,
            Mode::Downloads => 3,
            Mode::Library => 4,
            Mode::Settings => 5,
        }
    }

    /// Leave the current page, remembering where it was scrolled to. The
    /// caller still resets the scroll to zero for the incoming page.
    pub(super) fn leave_page(&mut self) {
        self.saved_scroll[Self::mode_slot(self.mode)] = self.scroll;
    }

    /// Return to `mode` at the offset the user last saw, clamped to the new
    /// content height (the list may have changed while the page was away).
    pub(super) fn return_to(&mut self, mode: Mode) {
        let saved = self.saved_scroll[Self::mode_slot(mode)];
        self.mode = mode;
        let max = self.max_scroll();
        self.set_scroll(saved.clamp(0, max));
    }

    /// Back/Esc from a detail or utility page: keep where that page was and
    /// land back on the list at the row the user came from.
    pub(super) fn back_to_browse(&mut self) {
        if self.mode == Mode::Detail {
            self.leave_page();
        }
        self.return_to(Mode::Browse);
    }

    /// The current scroll belongs to the page being left; record it first.
    pub(super) fn save_view(&mut self) {
        self.leave_page();
        persist::save_view(&persist::ViewState {
            source_filter: self.source_filter.clone(),
            active_nav: self.active_nav,
            nav_label: self
                .nav
                .get(self.active_nav)
                .map(|n| n.label.clone())
                .unwrap_or_default(),
            scroll: self.saved_scroll.to_vec(),
        });
    }

    /// Painting offset in DIPs. This is the eased, sub-pixel value, and hit
    /// testing reads the same number, so a click always lands on the card
    /// that is actually under the pointer.
    pub(crate) fn scroll_px(&self) -> f32 {
        self.scroll_frac
    }

    /// Queue a jump (keyboard paging, Home/End) through the same curve. Its
    /// sqrt duration keeps even a full-page leap under half a second, where a
    /// distance-proportional duration would feel like waiting.
    pub(super) fn scroll_to(&mut self, target: i32) {
        let max = self.max_scroll() as f32;
        self.animate_scroll_to((target as f32).clamp(0.0, max));
    }

    /// Start or retarget the scroll animation toward `target`, keeping the
    /// velocity the list already has — Chromium's `UpdateTarget`. Carrying
    /// the velocity across is the whole trick: a burst of notches accelerates
    /// smoothly instead of stopping and restarting at every one of them.
    pub(super) fn animate_scroll_to(&mut self, target: f32) {
        let max = self.max_scroll() as f32;
        let target = target.clamp(0.0, max);
        let now = Instant::now();
        match self.scroll_curve.as_mut() {
            Some(c) => c.retarget(target, now),
            None => {
                let from = self.scroll_frac.clamp(0.0, max);
                self.scroll_curve = Some(ScrollCurve::new(from, target, now, 0.0));
            }
        }
        self.scroll_target = target;
        if self.scroll_trace {
            net::log(&format!(
                "ANIM from={:.1} to={:.1} max={:.1}",
                self.scroll_frac, target, max
            ));
        }
        self.start_anim();
    }

    /// A classic mouse reports exact multiples of `WHEEL_DELTA` (120) per
    /// message; precision touchpads stream arbitrary fractions of it. The
    /// multiples glide, the fractions follow the finger — see [`Self::scroll_by`].
    pub(super) fn delta_is_notch(delta: i32) -> bool {
        delta != 0 && delta % 120 == 0
    }

    /// Wheel scrolling splits by input device, because the two speak in
    /// different units:
    ///
    /// * A precision touchpad (and free-spin wheels) streams many small
    ///   deltas. Those follow 1:1 — any easing shows up as the list trailing
    ///   the finger. Sub-DIP deltas are kept, not rounded, so the small
    ///   per-message movements accumulate instead of collapsing to zero and
    ///   then jumping a whole notch at once. The hand has taken over, so a
    ///   running animation is dropped rather than fighting the finger.
    /// * A classic mouse notch arrives as ±WHEEL_DELTA (120). It adds its
    ///   travel to the target and retargets the Chromium curve — exactly what
    ///   Chrome and Edge do. Page speed grows with the rolling rate, every
    ///   notch carries its velocity into the next, and the list lands on the
    ///   accumulated total instead of coasting past what the hand asked for.
    pub(super) fn scroll_by(&mut self, delta: f32, smooth: bool) {
        let max = self.max_scroll() as f32;
        if smooth {
            // Touchpad deltas are throttled to a third of their raw amount:
            // the fraction is kept so sub-DIP movements still accumulate.
            self.scroll_curve = None;
            let v = (self.scroll_frac + delta / 3.0).clamp(0.0, max);
            self.scroll_frac = v;
            self.scroll_target = v;
            self.scroll = v.round() as i32;
        } else {
            // Free-spin wheels pack several notches into one message (±240,
            // ±480…); each carries its own slice of travel.
            let target = self.scroll_target + (delta / 120.0) * WHEEL_NOTCH_TRAVEL;
            self.animate_scroll_to(target);
        }
    }

    /// Retarget the selection pill; called whenever the active row changes.
    pub(super) fn move_pill(&mut self) {
        self.nav_pill.set(self.nav_y(self.active_nav));
        self.start_anim();
    }

    /// Bring a sidebar row back into view when it is selected from elsewhere
    /// (keyboard, or a category opened programmatically).
    pub(super) fn reveal_nav(&mut self, i: usize) {
        if self.nav_scroll_max <= 0.5 {
            return;
        }
        // The sidebar follows its target exponentially from here; a wheel
        // glide would fight the reposition.
        self.nav_glide = None;
        let footer_top = self.height as f32 - STATUS_H - 40.0;
        let top = self.nav_y(i);
        let bottom = top + NAV_ROW_H;
        let view_top = TOP_H + 8.0;
        if top - self.nav_scroll_target < view_top {
            self.nav_scroll_target = (top - view_top).max(0.0);
        } else if bottom - self.nav_scroll_target > footer_top {
            self.nav_scroll_target = (bottom - footer_top).min(self.nav_scroll_max);
        }
        self.start_anim();
    }

    /// The two fixed rows above the category list.
    pub(super) fn base_nav() -> Vec<NavItem> {
        vec![
            NavItem {
                label: "推荐".into(),
                classes: vec![("soft".into(), "-1".into())],
                cats: Vec::new(),
                kind: NavKind::Browse,
                group: 0,
                glyph: NAV_GLYPH_HOME,
            },
            NavItem {
                label: "我的软件".into(),
                classes: Vec::new(),
                cats: Vec::new(),
                kind: NavKind::Library,
                group: 1,
                glyph: NAV_GLYPH_LIBRARY,
            },
        ]
    }

    /// Rebuild the sidebar from [`CATEGORIES`]. The rows are fixed rather than
    /// derived from the source's class list, so the sidebar no longer grows or
    /// reorders with whatever taxonomy the store happens to return today, and
    /// a class the store removed cannot take a whole group of apps with it —
    /// the merged rows still collect those apps by category name.
    pub(super) fn load_nav(&mut self) {
        let previous = self.nav.get(self.active_nav).map(|n| n.label.clone());
        self.nav = Self::base_nav();
        self.nav_scroll = 0.0;
        self.nav_scroll_target = 0.0;
        self.nav_glide = None;
        for d in CATEGORIES {
            self.nav.push(NavItem {
                label: d.label.into(),
                classes: d
                    .classes
                    .iter()
                    .map(|(c, i)| ((*c).to_string(), (*i).to_string()))
                    .collect(),
                cats: d.aliases.iter().map(|s| (*s).to_string()).collect(),
                kind: NavKind::Browse,
                group: 2,
                glyph: d.glyph,
            });
        }
        // Restore by label: the index moves whenever the taxonomy is edited,
        // and landing on the wrong category after an update reads as a bug.
        self.active_nav = previous
            .and_then(|label| self.nav.iter().position(|n| n.label == label))
            .unwrap_or(0);
        self.nav_pill.snap(self.nav_y(self.active_nav));
    }

    pub(super) fn next_epoch(&mut self) -> u64 {
        self.list_epoch += 1;
        self.list_epoch
    }

    /// Push the configured theme into the renderer and the title bar. Called at
    /// start-up, when the user picks another theme or accent, and when Windows
    /// reports a personalisation change while the preference is "follow
    /// system".
    pub(crate) fn apply_theme(&mut self) {
        let dark = match self.settings.theme {
            source::Theme::Light => false,
            source::Theme::Dark => true,
            source::Theme::System => gfx::system_dark(),
        };
        // The accent is a separate switch: a user may pin the light theme and
        // still want the wallpaper's colour (or the reverse). High contrast
        // wins over both: Windows' chosen foreground/background pair is the
        // one the user can actually read.
        let high_contrast = gfx::system_high_contrast();
        let accent = match self.settings.accent {
            source::AccentMode::System => gfx::system_accent(),
            source::AccentMode::Brand => None,
        };
        if self.gfx.set_theme(dark, accent, high_contrast) {
            self.invalidate();
        }
        let p = self.gfx.pal;
        // DWMWA_USE_IMMERSIVE_DARK_MODE = 20 on Windows 10 1809+.
        let value: i32 = if dark { 1 } else { 0 };
        // 35/34/36 are Win11-only; older builds ignore them, which is fine —
        // the frame then keeps the OS default instead of turning black.
        let caption = if high_contrast {
            p.panel
        } else {
            p.panel.mix(p.accent, 0.06)
        };
        let frame = if high_contrast { p.border } else { p.accent };
        let caption_color = colorref(caption);
        let frame_color = colorref(frame);
        let text_color = colorref(p.text);
        unsafe {
            let _ = DwmSetWindowAttribute(
                self.hwnd,
                DWMWINDOWATTRIBUTE(20),
                &value as *const i32 as *const c_void,
                4,
            );
            let _ = DwmSetWindowAttribute(
                self.hwnd,
                DWMWINDOWATTRIBUTE(35),
                &caption_color as *const u32 as *const c_void,
                4,
            );
            let _ = DwmSetWindowAttribute(
                self.hwnd,
                DWMWINDOWATTRIBUTE(34),
                &frame_color as *const u32 as *const c_void,
                4,
            );
            let _ = DwmSetWindowAttribute(
                self.hwnd,
                DWMWINDOWATTRIBUTE(36),
                &text_color as *const u32 as *const c_void,
                4,
            );
        }
    }

    pub(super) fn select_nav(&mut self, idx: usize) {
        if idx >= self.nav.len() {
            return;
        }
        // Retire every list request started for an earlier page. Without
        // this, going 聊天社交 → 推荐 while the class request is still in
        // flight leaves `list_epoch` untouched: the reply lands a second
        // later with the old title and rows, and the page visibly flips to
        // 聊天社交 although 推荐 is still the selected row.
        let epoch = self.next_epoch();
        let item = self.nav[idx].clone();
        self.active_nav = idx;
        self.save_view();
        self.move_pill();
        self.reveal_nav(idx);
        self.focus_search = false;
        self.mode = Mode::Browse;
        self.set_scroll(0);
        match item.kind {
            NavKind::Library => {
                self.show_library();
                return;
            }
            NavKind::Browse => {}
        }
        // The landing page already holds every source in memory; re-requesting
        // it would replace 736 rows with one Lenovo page.
        if idx == 0 && !self.home.is_empty() {
            self.set_apps(self.home.clone(), "推荐应用");
            return;
        }
        // Rows we already hold for this category: paint them immediately so a
        // click never waits for the network, whether or not the token is ready.
        let local: Vec<App> = self
            .home
            .iter()
            .filter(|a| {
                a.category
                    .as_deref()
                    .is_some_and(|c| item.cats.iter().any(|k| k == c))
            })
            .cloned()
            .collect();
        // Before the token arrives a network category request can only fail.
        // Paint the local rows now and leave the online fill-in to `WM_APP_DATA`,
        // when the token lands — the click is never dropped or left spinning.
        if self.token.is_empty() {
            self.set_apps_opts(local, &item.label, true);
            self.loading = false;
            self.status = format!(
                "「{}」·  已显示本地 {} 款  ·  联网后补全…",
                item.label,
                self.apps.len()
            );
            return;
        }
        if local.is_empty() {
            self.status = format!("正在加载「{}」…", item.label);
            self.loading = true;
            self.invalidate();
        } else {
            self.set_apps_opts(local, &item.label, true);
            self.loading = true;
            self.status = format!(
                "「{}」·  已显示本地 {} 款  ·  正在补全…",
                item.label,
                self.apps.len()
            );
        }
        let h = self.hwnd_usize();
        let token = self.token.clone();
        let label = item.label.clone();
        // Rows of every other source that belong to this category, already in
        // memory: a category page is "the store's page plus whoever else has a
        // matching category", with no extra request. A merged row matches any
        // of its aliases, which is what keeps Tencent and GitHub apps visible
        // under the wider labels.
        let extra: Vec<App> = self
            .home
            .iter()
            .filter(|a| {
                !a.id.starts_with('L')
                    && a.category
                        .as_deref()
                        .is_some_and(|c| item.cats.iter().any(|k| k == c))
            })
            .cloned()
            .collect();
        let classes = item.classes.clone();
        std::thread::spawn(move || {
            // A merged row is several source buckets. Fetch them in parallel so
            // the page waits for the slowest request, not the sum of them.
            let results: Vec<Result<Vec<App>, String>> = std::thread::scope(|s| {
                let handles: Vec<_> = classes
                    .iter()
                    .map(|(code, id)| {
                        let token = &token;
                        s.spawn(move || net::class_apps(token, code, id, 36))
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| h.join().unwrap_or_else(|_| Err("分类请求线程崩溃".into())))
                    .collect()
            });
            let r = Self::merge_category_rows(results, &label, extra);
            post(h, WM_APP_LIST, Payload::List(r, epoch));
        });
    }

    /// Fold the per-bucket answers of one sidebar row into a single page.
    ///
    /// A merged row asks several source buckets; any of them may time out.
    /// Keep whatever answered, relabel the rows to the sidebar label so the
    /// page reads consistently, append the in-memory rows of the other sources
    /// and dedup — and only report an error when nothing at all came back and
    /// the page would otherwise be empty.
    pub(super) fn merge_category_rows(
        results: Vec<Result<Vec<App>, String>>,
        label: &str,
        extra: Vec<App>,
    ) -> Result<(Vec<App>, String), String> {
        let mut merged: Vec<App> = Vec::new();
        let mut failure: Option<String> = None;
        for r in results {
            match r {
                Ok(mut v) => {
                    for a in &mut v {
                        a.source = Some(crate::source::LENOVO.into());
                        a.category = Some(label.to_string());
                    }
                    merged.extend(v);
                }
                Err(e) => failure = Some(e),
            }
        }
        if merged.is_empty() {
            return match failure {
                Some(e) if extra.is_empty() => Err(e),
                _ => Ok((crate::source::dedup(extra), label.to_string())),
            };
        }
        merged.extend(extra);
        Ok((crate::source::dedup(merged), label.to_string()))
    }

    /// Utility pages are opened from icons rather than navigation rows, so
    /// they leave `active_nav` alone: pressing Esc returns to the category the
    /// user was browsing instead of jumping back to the top.
    pub(crate) fn open_updates(&mut self) {
        self.next_epoch();
        self.focus_search = false;
        self.leave_page();
        self.mode = Mode::Updates;
        self.set_scroll(0);
        self.bump_page();
        self.show_updates();
    }

    pub(crate) fn open_downloads(&mut self) {
        self.next_epoch();
        self.focus_search = false;
        self.leave_page();
        self.mode = Mode::Downloads;
        self.set_scroll(0);
        self.bump_page();
        self.status = format!(
            "下载管理  ·  {} 个任务  ·  {} 个进行中",
            self.downloads.len(),
            self.active_count()
        );
        self.invalidate();
    }

    pub(crate) fn open_settings(&mut self) {
        self.next_epoch();
        self.focus_search = false;
        self.leave_page();
        self.mode = Mode::Settings;
        self.set_scroll(0);
        self.field = None;
        self.bump_page();
        self.refresh_diagnostics();
        self.status = "设置  ·  修改立即保存到本机".into();
        self.invalidate();
    }

    /// Re-read the diagnostics summary so opening settings — or clicking one
    /// of its cache buttons — shows the current numbers instead of a stale
    /// snapshot from the previous visit.
    pub(crate) fn refresh_diagnostics(&mut self) {
        let d = crate::db::diagnostics();
        self.diag_storage = d.storage;
        self.diag_sources = d.sources;
    }

    pub(crate) fn do_search(&mut self) {
        self.search_select_all = false;
        // The remote answer replaces the local preview; typing again starts a
        // fresh preview rather than mixing the two lists.
        self.search_preview = false;
        self.load_error = None;
        let kw = self.search_text().trim().to_string();
        if kw.is_empty() {
            self.select_nav(0);
            return;
        }
        let epoch = self.next_epoch();
        self.mode = Mode::Browse;
        self.set_scroll(0);
        self.status = format!("正在搜索「{}」…", kw);
        self.loading = true;
        self.invalidate();
        let h = self.hwnd_usize();
        let token = self.token.clone();
        // Tencent and custom rows have no search endpoint, so their part of
        // the search is answered from the catalog already in memory.
        let local = self.catalog_all.clone();
        std::thread::spawn(move || {
            let r = net::search(&token, &kw).map(|mut remote| {
                for a in &mut remote {
                    if a.source.is_none() {
                        a.source = Some(crate::source::LENOVO.into());
                    }
                }
                for a in crate::source::search_pool(&local, &kw) {
                    if !remote.iter().any(|x| x.id == a.id) {
                        remote.push(a);
                    }
                }
                (remote, format!("搜索：{}", kw))
            });
            post(h, WM_APP_LIST, Payload::List(r, epoch));
        });
    }

    pub(super) fn open_detail(&mut self, idx: usize) {
        if idx >= self.apps.len() {
            return;
        }
        self.detail_epoch += 1;
        let epoch = self.detail_epoch;
        // A class or search reply landing while the detail page is open
        // must not flip `mode` back to Browse and close the page under the
        // user. The detail keeps its own epoch; the list request is retired.
        self.next_epoch();
        self.leave_page();
        self.mode = Mode::Detail;
        self.detail_index = idx;
        self.detail_extra = None;
        self.set_scroll(0);
        self.status = "应用详情  ·  已装应用可直接打开，也可重新下载安装包".into();
        self.invalidate();
        let h = self.hwnd_usize();
        let token = self.token.clone();
        let id = self.apps[idx].id.clone();
        if !self.apps[idx].has_remote_detail() {
            // Only the Lenovo API has a details endpoint. For other sources
            // the list metadata is the truth; asking would just log an error.
            self.status = "应用详情  ·  信息来自应用目录".into();
            self.invalidate();
            return;
        }
        std::thread::spawn(move || {
            post(
                h,
                WM_APP_DETAIL,
                Payload::Detail(net::details(&token, &id), epoch),
            );
        });
    }

    /// The primary action is state-aware: an active task cancels, a finished
    /// one opens the folder, an installed up-to-date app launches, an outdated
    /// app (or "re-download") fetches a package, everything else downloads.
    pub(super) fn start_download(&mut self, idx: usize, force: bool) {
        let Some(app) = self.apps.get(idx).cloned() else {
            return;
        };
        let existing = self.task_for(&app.name).map(|t| (t.id, t.state));
        if let Some((id, state)) = existing {
            match state {
                // Pausing keeps the partial bytes on disk, so the same button
                // can continue later (and after a restart) instead of starting
                // the transfer over.
                DlState::Downloading | DlState::Queued => self.pause_task(id),
                DlState::Paused => self.resume_task(id),
                DlState::Failed | DlState::Canceled => self.retry_task(id),
                DlState::Done => {
                    // A finished primary action installs the package. The
                    // install path is verified by install_task; users who want
                    // just the file can use "打开位置" in the download centre.
                    self.install_task(id);
                }
            }
            return;
        }
        if !force {
            let version = if self.mode == Mode::Detail {
                self.detail_extra.as_ref().and_then(|d| d.version.clone())
            } else {
                None
            }
            .or_else(|| app.version.clone());
            if let Some(info) = self.inventory.status(&app.name, version.as_deref())
                && !info.outdated
            {
                if let Some(target) = info.launch {
                    self.launch_installed(&app.name, &target);
                } else {
                    let v = if info.version.is_empty() {
                        String::new()
                    } else {
                        format!("（{}）", info.version)
                    };
                    self.status = format!(
                        "{} 已在本机安装{}  ·  如需安装包，请在详情页点「重新下载」",
                        app.name, v
                    );
                }
                self.invalidate();
                return;
            }
        }
        let url = self
            .detail_extra
            .as_ref()
            .and_then(|d| d.download_url.clone())
            .filter(|u| u.starts_with("http"))
            .unwrap_or_else(|| app.download_url());
        // A packaged (MSIX) row cannot be installed by a third-party process:
        // the Store publishes no package URL to anyone but its own client, and
        // the catalogue only carries the product id. Be honest about the hop,
        // and watch the package repository afterwards so the card turns into
        // 打开 by itself instead of staying on 获取.
        if let Some(pid) = url.strip_prefix("store:") {
            match crate::store::open_page(pid) {
                Ok(()) => {
                    self.status = format!(
                        "「{}」由微软商店安装  ·  装好后这里会自动变成「打开」",
                        app.name
                    );
                    self.store_watch = Some((
                        app.name.clone(),
                        Instant::now() + Duration::from_secs(600),
                        Instant::now() + STORE_WATCH_EVERY,
                    ));
                }
                Err(e) => self.status = format!("无法打开微软商店：{}", e),
            }
            self.invalidate();
            return;
        }
        let id = self.new_download(
            &app.name,
            &url,
            app.logo_url().map(str::to_string),
            app.hash.clone(),
            app.publisher.clone(),
            app.portable,
        );
        self.start_task(id);
    }

    /// Only a verified `.exe` from the uninstall key, or an MSIX package root,
    /// reaches this function. A path goes straight to CreateProcess, never
    /// through a shell; a package root is activated by the shell's own manager.
    pub(super) fn launch_installed(&mut self, name: &str, target: &Launch) {
        match target {
            Launch::Store(folder) => {
                self.status = match crate::appx::launch(folder) {
                    Ok(()) => format!("已启动 {}", name),
                    Err(e) => format!("无法启动 {}：{}  ·  可在开始菜单里打开", name, e),
                };
            }
            Launch::Exe(path) => {
                let mut cmd = std::process::Command::new(path);
                if let Some(dir) = path.parent() {
                    cmd.current_dir(dir);
                }
                self.status = match cmd.spawn() {
                    Ok(_) => format!("已启动 {}", name),
                    Err(e) => format!("无法启动 {}：{}  ·  可在详情页重新下载安装包", name, e),
                };
            }
        }
    }
}
