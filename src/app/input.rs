//! Text editing, focus navigation and pointer hit-testing for the window.

use super::*;

impl AppState {
    pub(super) fn search_text(&self) -> String {
        String::from_utf16_lossy(&self.search)
    }

    /// The input field is a real rectangle; the old hit-test treated the whole
    /// header strip as the field, so clicks near the title focused it.
    pub(super) fn search_box_rect(&self) -> D2D_RECT_F {
        Self::search_box_rect_at(self.width as f32)
    }

    /// The search field ends 12 px left of the search button. The right side of
    /// the header is now shared with the downloads / updates icons.
    pub(super) fn search_box_rect_at(w: f32) -> D2D_RECT_F {
        gfx::rect(252.0, 18.0, (w - 216.0).max(392.0), 54.0)
    }

    pub(super) fn blur_search(&mut self) {
        self.focus_search = false;
        self.search_select_all = false;
        self.caret_on = false;
        self.high_surrogate = None;
    }

    /// Filter the in-memory catalog as the user types.
    ///
    /// Searching used to happen only on Enter, so a typo cost a network round
    /// trip and the box looked dead until then. The catalog is already
    /// resident, and one substring pass over ~850 names costs far less than a
    /// millisecond, which is cheap enough for every keystroke.
    ///
    /// The pool is `home`, not `catalog_all`: the latter holds whatever the
    /// open page displays, so searching from a category page would silently
    /// miss everything outside that category.
    pub(super) fn preview_search(&mut self) {
        // Not tied to focus: a background catalog refresh has to be able to
        // re-filter the list even after the box lost focus.
        if self.field.is_some() {
            return;
        }
        let kw = self.search_text();
        let kw = kw.trim().to_string();
        if kw.is_empty() {
            if self.search_preview {
                self.search_preview = false;
                // Leaving the preview retires any search request still in
                // flight so its rows cannot replace the restored page.
                self.next_epoch();
                if !self.home.is_empty() {
                    self.set_apps(self.home.clone(), "推荐应用");
                }
            }
            return;
        }
        // Typing again supersedes a remote search already on its way.
        self.next_epoch();
        let pool: &[App] = if self.home.is_empty() {
            &self.catalog_all
        } else {
            &self.home
        };
        let hits = crate::source::search_pool(pool, &kw);
        let n = hits.len();
        self.search_preview = true;
        self.apps = hits;
        // Search replaces the list, so its derived labels and installed-state
        // cache must follow. They used to be left from the previous page: a
        // search returning more rows than the category it started from read
        // past the end of the label vector while painting.
        self.refresh_card_derived();
        // One synthetic entry keeps the chip row honest ("全部源 17")
        // without listing per-source counts that would describe the whole
        // catalog instead of what is on screen.
        self.sources.clear();
        self.source_counts.clear();
        self.source_counts.push(n);
        self.source_filter = None;
        self.list_title = format!("搜索：{}", kw);
        self.mode = Mode::Browse;
        self.loading = false;
        self.set_scroll(0);
        self.status = if n == 0 {
            format!("本地目录没有「{}」  ·  回车联网搜索  ·  Esc 清空", kw)
        } else {
            format!("本地匹配 {} 个  ·  按回车联网搜索更多", n)
        };
        self.invalidate();
    }

    /// Start of the UTF-16 character before `at` (never splits a surrogate).
    pub(super) fn prev_boundary(units: &[u16], at: usize) -> usize {
        if at == 0 {
            return 0;
        }
        let mut i = at - 1;
        if (0xDC00..=0xDFFF).contains(&units[i]) && i > 0 {
            i -= 1;
        }
        i
    }

    pub(super) fn next_boundary(units: &[u16], at: usize) -> usize {
        if at >= units.len() {
            return units.len();
        }
        let mut i = at + 1;
        if (0xD800..=0xDBFF).contains(&units[at])
            && i < units.len()
            && (0xDC00..=0xDFFF).contains(&units[i])
        {
            i += 1;
        }
        i
    }

    pub(super) fn search_insert(&mut self, text: &str) {
        if self.search_select_all {
            self.search.clear();
            self.search_caret = 0;
            self.search_select_all = false;
        }
        Self::edit_insert(&mut self.search, &mut self.search_caret, text);
        self.caret_on = true;
        self.preview_search();
        self.invalidate();
    }

    pub(super) fn search_backspace(&mut self) {
        if self.search_select_all {
            self.search.clear();
            self.search_caret = 0;
            self.search_select_all = false;
        } else {
            Self::edit_backspace(&mut self.search, &mut self.search_caret);
        }
        self.caret_on = true;
        self.preview_search();
        self.invalidate();
    }

    pub(super) fn search_delete(&mut self) {
        if self.search_select_all {
            self.search.clear();
            self.search_caret = 0;
            self.search_select_all = false;
        } else {
            Self::edit_delete(&mut self.search, &mut self.search_caret);
        }
        self.caret_on = true;
        self.preview_search();
        self.invalidate();
    }

    pub(super) fn search_move(&mut self, delta: isize) {
        self.search_select_all = false;
        Self::edit_move(&self.search, &mut self.search_caret, delta);
        self.caret_on = true;
        self.invalidate();
    }

    pub(super) fn search_move_edge(&mut self, end: bool) {
        self.search_select_all = false;
        Self::edit_edge(&self.search, &mut self.search_caret, end);
        self.caret_on = true;
        self.invalidate();
    }

    // --- shared single-line editing primitives ------------------------------

    pub(super) fn edit_insert(buf: &mut Vec<u16>, caret: &mut usize, text: &str) {
        let units: Vec<u16> = text
            .encode_utf16()
            .filter(|c| *c >= 0x20 && *c != 0x7F)
            .collect();
        if units.is_empty() {
            return;
        }
        let at = (*caret).min(buf.len());
        buf.splice(at..at, units.iter().copied());
        *caret = at + units.len();
    }

    pub(super) fn edit_backspace(buf: &mut Vec<u16>, caret: &mut usize) {
        let start = Self::prev_boundary(buf, *caret);
        if start < *caret {
            buf.drain(start..*caret);
            *caret = start;
        }
    }

    pub(super) fn edit_delete(buf: &mut Vec<u16>, caret: &mut usize) {
        let end = Self::next_boundary(buf, *caret);
        if end > *caret {
            buf.drain(*caret..end);
        }
    }

    pub(super) fn edit_move(buf: &[u16], caret: &mut usize, delta: isize) {
        *caret = if delta < 0 {
            Self::prev_boundary(buf, *caret)
        } else {
            Self::next_boundary(buf, *caret).min(buf.len())
        };
    }

    pub(super) fn edit_edge(buf: &[u16], caret: &mut usize, end: bool) {
        *caret = if end { buf.len() } else { 0 };
    }

    /// Buffer behind the focused settings input.
    pub(crate) fn field_text(&mut self) -> Option<&mut Vec<u16>> {
        match self.field {
            Some(Field::SourceName) => Some(&mut self.src_name),
            Some(Field::SourceUrl) => Some(&mut self.src_url),
            None => None,
        }
    }

    /// Clicking inside the field positions the caret at the nearest measured
    /// glyph boundary instead of always appending to the end.
    pub(super) fn search_set_caret_x(&mut self, x: f32) {
        const LEFT: f32 = 252.0 + 14.0;
        let target = (x - LEFT).max(0.0);
        let units = self.search.clone();
        let mut best = 0usize;
        let mut best_d = f32::MAX;
        for i in 0..=units.len() {
            if i > 0 && i < units.len() && (0xDC00..=0xDFFF).contains(&units[i]) {
                continue;
            }
            let prefix = String::from_utf16_lossy(&units[..i]);
            let w = self.gfx.measure_width(&prefix, 13, false);
            let d = (w - target).abs();
            if d < best_d {
                best_d = d;
                best = i;
            }
        }
        self.search_caret = best;
        self.search_select_all = false;
        self.caret_on = true;
        self.high_surrogate = None;
    }

    pub(super) fn paste_text(&mut self) {
        use windows::Win32::Foundation::HGLOBAL;
        use windows::Win32::System::DataExchange::*;
        use windows::Win32::System::Memory::*;
        const CF_UNICODETEXT: u32 = 13;
        unsafe {
            if OpenClipboard(Some(self.hwnd)).is_err() {
                return;
            }
            let text = (|| -> Option<String> {
                let handle = GetClipboardData(CF_UNICODETEXT).ok()?;
                if handle.0.is_null() {
                    return None;
                }
                let mem = HGLOBAL(handle.0);
                let ptr = GlobalLock(mem) as *const u16;
                if ptr.is_null() {
                    return None;
                }
                let mut len = 0usize;
                while *ptr.add(len) != 0 && len < 4096 {
                    len += 1;
                }
                let s = String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len));
                let _ = GlobalUnlock(mem);
                Some(s)
            })();
            let _ = CloseClipboard();
            if let Some(s) = text {
                let clean: String = s
                    .chars()
                    .map(|c| if c.is_control() { ' ' } else { c })
                    .collect();
                // Paste goes wherever the caret is: search box or a settings
                // input, whichever currently has keyboard focus.
                self.typed_text(&clean);
            }
        }
    }

    /// Insert typed characters into whichever single-line field has focus.
    pub(super) fn typed_text(&mut self, text: &str) {
        match self.field {
            Some(Field::SourceName) => {
                Self::edit_insert(&mut self.src_name, &mut self.field_caret, text)
            }
            Some(Field::SourceUrl) => {
                Self::edit_insert(&mut self.src_url, &mut self.field_caret, text)
            }
            None => {
                self.search_insert(text);
                return;
            }
        }
        self.caret_on = true;
        self.invalidate();
    }

    /// Buffer + caret of the focused settings input.
    pub(super) fn field_pair(&mut self) -> Option<(&mut Vec<u16>, &mut usize)> {
        let caret = &mut self.field_caret;
        match self.field {
            Some(Field::SourceName) => Some((&mut self.src_name, caret)),
            Some(Field::SourceUrl) => Some((&mut self.src_url, caret)),
            None => None,
        }
    }

    /// Editing keys for the settings inputs. Returns true when consumed.
    pub(super) fn field_key(&mut self, key: usize) -> bool {
        if self.field.is_none() {
            return false;
        }
        let ctrl = unsafe { GetKeyState(VK_CONTROL.0 as i32) } < 0;
        match key {
            13 => {
                settings_ui::commit_custom(self);
                return true;
            }
            86 if ctrl => {
                self.paste_text();
                return true;
            }
            _ => {}
        }
        let Some((buf, caret)) = self.field_pair() else {
            return false;
        };
        match key {
            8 => Self::edit_backspace(buf, caret),
            46 => Self::edit_delete(buf, caret),
            37 => Self::edit_move(buf, caret, -1),
            39 => Self::edit_move(buf, caret, 1),
            36 => Self::edit_edge(buf, caret, false),
            35 => Self::edit_edge(buf, caret, true),
            _ => return false,
        }
        self.caret_on = true;
        self.invalidate();
        true
    }

    // -----------------------------------------------------------------------
    // Hit testing: one source of truth for hover and click.
    // -----------------------------------------------------------------------

    pub(crate) fn hit_test(&self, x: f32, y: f32) -> Option<(u8, usize)> {
        let w = self.width as f32;
        let h = self.height as f32;
        if y < TOP_H {
            if in_rect(x, y, self.search_box_rect()) {
                return Some((HIT_SEARCH_BOX, 0));
            }
            if in_rect(x, y, Self::search_button_rect(w)) {
                return Some((HIT_SEARCH_BTN, 0));
            }
            if in_rect(x, y, Self::top_dl_rect(w)) {
                return Some((HIT_TOP_DL, 0));
            }
            if in_rect(x, y, Self::top_updates_rect(w)) {
                return Some((HIT_TOP_UPDATES, 0));
            }
            return None;
        }
        if y > h - STATUS_H {
            if in_rect(x, y, Self::status_dl_rect(w, h)) || downloads::status_hit(self, x, y) {
                return Some((HIT_DL_NAV, 0));
            }
            return None;
        }
        if x < NAV_W {
            if in_rect(x, y, Self::gear_rect(h)) {
                return Some((HIT_SET_GEAR, 0));
            }
            // Only rows actually inside the scroll viewport can be clicked;
            // a row scrolled out of view must not steal a click that belongs
            // to the footer band.
            let footer_top = h - STATUS_H - 40.0;
            if y >= TOP_H && y <= footer_top {
                for i in 0..self.nav.len() {
                    if in_rect(x, y, self.nav_rect(i)) {
                        return Some((HIT_NAV, i));
                    }
                }
            }
            return None;
        }
        if self.scroll_max > 0 && x >= w - 16.0 {
            let (track, _) =
                Self::scrollbar_geometry(w, h, self.scroll_max as f32, self.scroll_px());
            if in_rect(x, y, track) {
                return Some((HIT_SCROLL_BAR, 0));
            }
        }
        match self.mode {
            Mode::Detail => {
                if in_rect(x, y, Self::back_rect()) {
                    return Some((HIT_BACK, 0));
                }
                if in_rect(x, y, Self::download_rect(w)) {
                    return Some((HIT_DOWNLOAD, 0));
                }
                if in_rect(x, y, Self::reinstall_rect(w))
                    && !self.detail_in_store()
                    && self.apps.get(self.detail_index).is_some_and(|a| {
                        self.inventory
                            .status(&a.name, a.version.as_deref())
                            .is_some()
                    })
                {
                    return Some((HIT_REINSTALL, 0));
                }
                None
            }
            Mode::Updates => updates_ui::hit_targets(self, x, y),
            Mode::Downloads => downloads::hit_targets(self, x, y),
            Mode::Library => library::hit_targets(self, x, y),
            Mode::Settings => settings_ui::hit_targets(self, x, y),
            Mode::Browse => {
                if self.load_error.is_some() && self.apps.is_empty() {
                    let card = gfx::rect(
                        NAV_W + PAD,
                        TOP_H + HERO_H + 40.0,
                        w - PAD,
                        TOP_H + HERO_H + 212.0,
                    );
                    if in_rect(x, y, Self::retry_catalog_rect(card)) {
                        return Some((HIT_RETRY_CATALOG, 0));
                    }
                }
                if in_rect(x, y, Self::hero_dl_rect(w)) {
                    return Some((HIT_DL_NAV, 0));
                }
                for (i, (r, _)) in self.source_chip_rects(w).iter().enumerate() {
                    if in_rect(x, y, *r) {
                        return Some((HIT_SOURCE, i));
                    }
                }
                // Only rows inside the list band can be hit: the banner owns
                // everything above it, so a card scrolled under the banner must
                // not steal a click meant for the banner's chips.
                if y >= LIST_TOP {
                    let (lo, hi) = self.visible_card_range(self.apps.len());
                    for i in lo..hi {
                        if let Some(c) = self.card_rect(i)
                            && x >= c.0
                            && x <= c.2
                            && y >= c.1
                            && y <= c.3
                        {
                            if in_rect(x, y, Self::install_rect(c)) {
                                return Some((HIT_INSTALL, i));
                            }
                            return Some((HIT_CARD, i));
                        }
                    }
                }
                None
            }
        }
    }

    pub(super) fn hit(&mut self, x: f32, y: f32) {
        let target = self.hit_test(x, y);
        // Same escape hatch as `ALLSTORE_SCROLL_TRACE`: a misbehaving hit-test
        // is otherwise invisible, since the click simply does nothing.
        if std::env::var_os("ALLSTORE_HIT_TRACE").is_some() {
            crate::net::log(&format!(
                "HIT {:.0},{:.0} w={} h={} scale={} scroll={} -> {target:?}",
                x, y, self.width, self.height, self.gfx.scale, self.scroll
            ));
        }
        if target == Some((HIT_SCROLL_BAR, 0)) {
            let w = self.width as f32;
            let h = self.height as f32;
            let (track, thumb) =
                Self::scrollbar_geometry(w, h, self.scroll_max as f32, self.scroll_px());
            if y >= thumb.top && y <= thumb.bottom {
                // Grab the thumb at the exact point under the pointer; the
                // next MOUSEMOVE must not make it jump by half its height.
                self.scroll_drag = Some(y - thumb.top);
            } else {
                let per_px = self.scroll_max as f32 / (track.bottom - track.top).max(1.0);
                let page = (thumb.bottom - thumb.top) * 0.8 * per_px;
                // A track click pages, and glides there on the same curve —
                // the page-sized leap should not teleport.
                let dist = if y < thumb.top { -page } else { page };
                self.animate_scroll_to(self.scroll_target + dist);
                self.invalidate();
            }
            unsafe {
                let _ = SetCapture(self.hwnd);
            }
            return;
        }
        if self.mode == Mode::Settings {
            // Only the page's own widgets are consumed here; nav, status bar and
            // header hits fall through to the shared handling below so leaving
            // the page still works.
            match target {
                Some((HIT_SET_FIELD, i)) => {
                    self.enter_field(i);
                    self.invalidate();
                    return;
                }
                Some((kind, i)) if settings_ui::owns(kind) => {
                    self.focus_search = false;
                    self.blur_search();
                    self.field = None;
                    settings_ui::apply(self, kind, i);
                    self.invalidate();
                    return;
                }
                _ => self.field = None,
            }
        }
        if target == Some((HIT_SEARCH_BOX, 0)) {
            self.search_set_caret_x(x);
        }
        self.enter_target(target);
    }

    /// Focus one of the two custom-source fields and put the caret at the end.
    /// Shared by the pointer path and the keyboard path, so Enter on a field
    /// behaves exactly like clicking into it.
    pub(super) fn enter_field(&mut self, i: usize) {
        self.focus_search = false;
        self.blur_search();
        self.field = Some(if i == 0 {
            Field::SourceName
        } else {
            Field::SourceUrl
        });
        let len = self.field_text().map(|v| v.len()).unwrap_or(0);
        self.field_caret = len;
        self.caret_on = true;
    }

    /// The non-geometric part of a click: enter search, blur it, dispatch.
    pub(super) fn enter_target(&mut self, target: Option<(u8, usize)>) {
        let into_field = target == Some((HIT_SEARCH_BOX, 0));
        self.focus_search = into_field;
        if !into_field {
            self.blur_search();
        }
        self.dispatch(target);
    }

    /// Every stop on the Tab chain for the current page and scroll position.
    ///
    /// Built from the same geometry the painter and `hit_test` use, in visual
    /// order: header, sidebar, then the page. A control that cannot be clicked
    /// right now (an off-screen row, the "get update" button when there is no
    /// release) is simply absent, so Tab never lands on something invisible.
    pub(crate) fn collect_focus(&self) -> Vec<FocusHit> {
        let w = self.width as f32;
        let h = self.height as f32;
        let mut out = Vec::with_capacity(64);
        out.push(FocusHit::new(self.search_box_rect(), HIT_SEARCH_BOX, 0));
        out.push(FocusHit::new(
            Self::search_button_rect(w),
            HIT_SEARCH_BTN,
            0,
        ));
        out.push(FocusHit::new(Self::top_dl_rect(w), HIT_TOP_DL, 0));
        out.push(FocusHit::new(Self::top_updates_rect(w), HIT_TOP_UPDATES, 0));
        let pane_bottom = h - STATUS_H - 8.0;
        for i in 0..self.nav.len() {
            let r = self.nav_rect(i);
            if r.bottom > TOP_H + 8.0 && r.top < pane_bottom - 36.0 {
                out.push(FocusHit::new(r, HIT_NAV, i));
            }
        }
        out.push(FocusHit::new(Self::gear_rect(h), HIT_SET_GEAR, 0));
        match self.mode {
            Mode::Settings => out.extend(settings_ui::focus_targets(self)),
            Mode::Updates => out.extend(updates_ui::focus_targets(self)),
            Mode::Downloads => out.extend(downloads::focus_targets(self)),
            Mode::Library => out.extend(library::focus_targets(self)),
            Mode::Detail => {
                out.push(FocusHit::new(Self::back_rect(), HIT_BACK, 0));
                if Self::download_rect(w).top < pane_bottom {
                    out.push(FocusHit::new(Self::download_rect(w), HIT_DOWNLOAD, 0));
                }
                if !self.detail_in_store()
                    && Self::reinstall_rect(w).top < pane_bottom
                    && self.apps.get(self.detail_index).is_some_and(|a| {
                        self.inventory
                            .status(&a.name, a.version.as_deref())
                            .is_some()
                    })
                {
                    out.push(FocusHit::new(Self::reinstall_rect(w), HIT_REINSTALL, 0));
                }
            }
            Mode::Browse => {
                if self.load_error.is_some() && self.apps.is_empty() {
                    let card = gfx::rect(
                        NAV_W + PAD,
                        TOP_H + HERO_H + 40.0,
                        w - PAD,
                        TOP_H + HERO_H + 212.0,
                    );
                    out.push(FocusHit::new(
                        Self::retry_catalog_rect(card),
                        HIT_RETRY_CATALOG,
                        0,
                    ));
                }
                out.push(FocusHit::new(Self::hero_dl_rect(w), HIT_DL_NAV, 0));
                for (i, (r, _)) in self.source_chip_rects(w).iter().enumerate() {
                    out.push(FocusHit::new(*r, HIT_SOURCE, i));
                }
                let (lo, hi) = self.visible_card_range(self.apps.len());
                for i in lo..hi {
                    if let Some(c) = self.card_rect(i)
                        && c.1 < pane_bottom
                        && c.3 > TOP_H
                    {
                        out.push(FocusHit::new(Self::install_rect(c), HIT_INSTALL, i));
                        out.push(FocusHit::new(gfx::rect(c.0, c.1, c.2, c.3), HIT_CARD, i));
                    }
                }
            }
        }
        out
    }

    pub(super) fn move_focus(&mut self, delta: isize) {
        let items = self.collect_focus();
        if items.is_empty() {
            return;
        }
        let len = items.len() as isize;
        let next = match self.focus {
            Some(i) if (i as isize) < len => (i as isize + delta + len) % len,
            _ if delta > 0 => 0,
            _ => len - 1,
        } as usize;
        self.focus = Some(next);
        self.focus_visible = true;
        // The field keeps its text; Tab only leaves it, so a half-typed source
        // is not committed or thrown away by an accidental Tab.
        self.field = None;
        self.blur_search();
        let r = items[next].rect;
        let h = self.height as f32;
        if r.left >= NAV_W {
            let top = TOP_H + 8.0;
            let bottom = h - STATUS_H - 8.0;
            if r.top < top {
                self.animate_scroll_to(self.scroll_target + (r.top - top));
            } else if r.bottom > bottom {
                self.animate_scroll_to(self.scroll_target + (r.bottom - bottom));
            }
        }
        self.start_anim();
        self.invalidate();
    }

    pub(super) fn activate_focused(&mut self) {
        let items = self.collect_focus();
        let Some(i) = self.focus.filter(|i| *i < items.len()) else {
            return;
        };
        let target = items[i].target;
        if self.mode == Mode::Settings && settings_ui::owns(target.0) {
            if target.0 == HIT_SET_FIELD {
                self.enter_field(target.1);
            } else {
                self.focus_search = false;
                self.blur_search();
                self.field = None;
                settings_ui::apply(self, target.0, target.1);
            }
        } else {
            self.enter_target(Some(target));
        }
        self.focus = None;
        self.focus_visible = false;
        self.invalidate();
    }

    /// A two-ring focus marker: a hairline in text colour to stay visible on
    /// any surface, then the accent on top. Drawn after the content clip so a
    /// card that scrolls under the header never leaves half a ring behind.
    pub(super) fn draw_focus_ring(&mut self) {
        if !self.focus_visible {
            return;
        }
        let items = self.collect_focus();
        let Some(i) = self.focus.filter(|i| *i < items.len()) else {
            return;
        };
        let p = self.gfx.pal;
        let r = items[i].rect;
        let halo = gfx::rect(r.left - 3.0, r.top - 3.0, r.right + 3.0, r.bottom + 3.0);
        self.gfx.outline(halo, 10.0, p.text, 1.0);
        self.gfx.outline(r, 8.0, p.accent, 2.0);
    }

    /// Apply a hit target. Shared with the right-click menu so a menu command
    /// follows exactly the same code path as the matching left click.
    pub(crate) fn dispatch(&mut self, target: Option<(u8, usize)>) {
        match target {
            Some((HIT_SEARCH_BTN, 0)) => self.do_search(),
            Some((HIT_NAV, i)) => {
                // A category switch is a local operation first: the cached
                // catalog is already on screen, so never bounce the click just
                // because the token register is still in flight.
                self.select_nav(i);
            }
            Some((HIT_BACK, 0)) => {
                self.back_to_browse();
                self.invalidate();
            }
            Some((HIT_RETRY_CATALOG, 0)) => {
                self.loading = true;
                self.load_error = None;
                self.status = "正在重新连接应用目录…".into();
                self.invalidate();
                start_load(self.hwnd_usize());
            }
            Some((HIT_SOURCE, i)) => {
                let next = if i == 0 {
                    None
                } else {
                    self.sources.get(i - 1).cloned()
                };
                self.set_source_filter(next);
            }
            Some((HIT_DOWNLOAD, 0)) => {
                let i = self.detail_index;
                self.start_download(i, false);
            }
            Some((HIT_REINSTALL, 0)) => {
                let i = self.detail_index;
                self.start_download(i, true);
            }
            Some((HIT_INSTALL, i)) => self.start_download(i, false),
            Some((HIT_CARD, i)) => self.open_detail(i),
            Some((HIT_DL_NAV, _)) | Some((HIT_TOP_DL, _)) => self.open_downloads(),
            Some((HIT_TOP_UPDATES, _)) => self.open_updates(),
            Some((HIT_SET_GEAR, _)) => self.open_settings(),
            Some((kind, i))
                if (HIT_DL_CANCEL..=HIT_DL_CLEAR).contains(&kind)
                    || matches!(kind, HIT_DL_INSTALL | HIT_DL_PAUSE) =>
            {
                downloads::apply(self, kind, i);
            }
            Some((kind, i))
                if kind == HIT_LIB_REFRESH
                    || (HIT_LIB_OPEN..=HIT_LIB_UNINSTALL).contains(&kind) =>
            {
                library::apply(self, kind, i);
            }
            Some((kind, i))
                if (HIT_CHECK..=HIT_ROW).contains(&kind)
                    || (HIT_IGNORED_LIST..=HIT_IGNORED_ALL).contains(&kind) =>
            {
                updates_ui::apply(self, kind, i);
            }
            _ => self.invalidate(),
        }
    }
}
