//! Window messages, background payloads and housekeeping tasks.

use super::*;

impl AppState {
    /// Repaint before returning to the message loop.
    ///
    /// `InvalidateRect` only queues a paint, and WM_PAINT is the lowest
    /// priority message there is, so a burst of input can pile up in front of
    /// it. Painting inline solved that by drawing once per message, but at
    /// 240 Hz each inline present also competes with the pacer's own frame,
    /// and a fast spin then pays two presents per notch — the queue grows and
    /// every click lands late.
    ///
    /// The fix is to let the pacer own the clock: an input path only marks the
    /// window dirty (and wakes the pacer), so ten notches in 300 ms collapse
    /// into the frames that actually fit between refreshes, each showing the
    /// newest state. Nothing is ever drawn twice for the same message.
    pub(super) fn request_frame(&mut self) {
        self.last_request = Instant::now();
        unsafe {
            let _ = InvalidateRect(Some(self.hwnd), None, false);
        }
        // Keep the compositor-paced clock alive while the hand is moving, so
        // the next vblank paints this state instead of waiting for WM_PAINT to
        // win the queue. Only a cold clock is started: restarting it on every
        // message would reset `last_tick` and shorten `dt`, which slows every
        // damping animation that reads it.
        if !self.anim_running {
            self.start_anim();
        }
    }

    pub(crate) fn invalidate(&self) {
        unsafe {
            let _ = InvalidateRect(Some(self.hwnd), None, false);
        }
    }

    // --- animation plumbing ------------------------------------------------

    /// Start the compositor-paced clock. Idempotent, so any state change can
    /// ask for it.
    pub(super) fn start_anim(&mut self) {
        self.last_tick = Instant::now();
        if !self.anim_running {
            if self.frame_probe {
                net::log("PACER start");
            }
            self.anim_running = true;
            start_pacer(self.hwnd);
        }
    }

    pub(super) fn stop_anim(&mut self) {
        if self.anim_running {
            if self.frame_probe {
                net::log("PACER stop");
            }
            self.anim_running = false;
            PACER_ON.store(false, Ordering::SeqCst);
            FRAME_PENDING.store(0, Ordering::SeqCst);
        }
    }

    /// Opt-in frame accounting. Logs the achieved frame rate, plus the mean
    /// and worst per-frame cost, once a second while animation is running.
    pub(super) fn note_frame(&mut self, paint: Duration) {
        if !self.frame_probe {
            return;
        }
        let ms = paint.as_secs_f32() * 1000.0;
        self.frame_count += 1;
        self.frame_total += ms;
        self.frame_max = self.frame_max.max(ms);
        let wall = self.frame_window.elapsed().as_secs_f32();
        if wall >= 1.0 {
            let n = self.frame_count as f32;
            net::log(&format!(
                "FRAME fps={:.0} paint_avg={:.2}ms paint_max={:.2}ms \
                 gap_max={:.1}ms gaps>8ms={} \
                 prep={:.2}/{:.2} chrome={:.2}/{:.2} content={:.2}/{:.2} \
                 status={:.2}/{:.2} present={:.2}/{:.2}",
                self.frame_count as f32 / wall,
                self.frame_total / n,
                self.frame_max,
                self.gap_max,
                self.gap_hits,
                self.cost_sum[0] / n,
                self.cost_worst[0],
                self.cost_sum[1] / n,
                self.cost_worst[1],
                self.cost_sum[2] / n,
                self.cost_worst[2],
                self.cost_sum[3] / n,
                self.cost_worst[3],
                self.cost_sum[4] / n,
                self.cost_worst[4],
            ));
            self.frame_window = Instant::now();
            self.frame_count = 0;
            self.frame_total = 0.0;
            self.frame_max = 0.0;
            self.cost_sum = [0.0; 5];
            self.cost_worst = [0.0; 5];
            self.gap_max = 0.0;
            self.gap_hits = 0;
        }
    }

    /// Advance every eased value once and repaint. `dt` is real elapsed time,
    /// so the easing takes the same wall-clock time at 60, 144 or 240 Hz — only
    /// the number of intermediate positions changes. That is what makes the
    /// same easing feel smooth on a 240 Hz panel instead of stepping at 60.
    pub(super) fn step_frame(&mut self) {
        let dt = self.last_tick.elapsed().as_secs_f32().clamp(0.001, 0.05);
        self.last_tick = Instant::now();
        // Logo uploads are on the frame clock: a fixed slice per frame keeps
        // the cost predictable, and the queue doubles as the "keep pacing"
        // signal so a batch still drains after the motion stops.
        self.pump_icon_inbox();
        // Whatever the viewport shows should never wait for another wheel
        // notch: the queue is refilled from the visible window each frame.
        self.queue_visible_icons();
        let m = self.motion_profile();
        let mut live = self.hover_anim.step_tuned(dt, m.rate);
        self.nav_pill.set(self.nav_y(self.active_nav));
        live |= self
            .nav_pill
            .step_spring_tuned(dt, &mut self.nav_pill_v, m.stiffness, m.damping);
        self.nav_pill_vis
            .set(if self.pill_visible() { 1.0 } else { 0.0 });
        live |= self.nav_pill_vis.step_tuned(dt, m.rate);
        live |= self.page_anim.step_tuned(dt, m.rate);
        live |= self.entry_anim.step_tuned(dt, m.rate);
        live |= self.status_anim.step_tuned(dt, m.rate);
        // The scroll curve owns `scroll_frac` while a wheel notch, a paged
        // jump or a track click is animating. It is Chromium's curve, so the
        // page eases in and out and lands exactly on the target; consecutive
        // notches retarget it and carry their velocity across, which is what
        // makes a spin read as one motion (see `ScrollCurve::retarget`).
        //
        // The paint uses `scroll_frac` directly, so motion is sub-pixel:
        // rounding to whole DIPs made every frame jump 2 device pixels at
        // 200 % scaling and read as stutter.
        if let Some(c) = self.scroll_curve.take() {
            let now = Instant::now();
            let max = self.max_scroll() as f32;
            let done = c.progress(now) >= 1.0;
            self.scroll_target = c.to.clamp(0.0, max);
            if done {
                // Rest exactly where the wheel pointed, not a fraction short.
                self.scroll_frac = self.scroll_target;
            } else {
                self.scroll_frac = c.value(now).clamp(0.0, max);
                self.scroll_curve = Some(c);
            }
            self.scroll = self.scroll_frac.round() as i32;
            if self.scroll_trace {
                net::log(&format!(
                    "SCROLL t={:.0} pos={:.1} target={:.1} vel={:.0}",
                    c.t0.elapsed().as_secs_f32() * 1000.0,
                    self.scroll_frac,
                    self.scroll_target,
                    c.velocity(now)
                ));
            }
            live = true;
        }
        // The sidebar glides the same way instead of teleporting by a whole
        // row per wheel notch.
        if let Some(g) = self.nav_glide.take() {
            let t = (g.t0.elapsed().as_secs_f32() / g.dur).min(1.0);
            let p = 1.0 - (1.0 - t).powi(3);
            self.nav_scroll = g.start + g.dist * p;
            if t >= 1.0 {
                self.nav_scroll = g.start + g.dist;
                self.nav_scroll_target = self.nav_scroll;
            } else {
                self.nav_glide = Some(g);
            }
            live = true;
        } else {
            let nd = self.nav_scroll_target - self.nav_scroll;
            if nd.abs() > 0.05 {
                self.nav_scroll += nd * (1.0 - (-dt * 18.0).exp());
                live = true;
            } else if self.nav_scroll != self.nav_scroll_target {
                self.nav_scroll = self.nav_scroll_target;
            }
        }
        if !live {
            // A pending logo upload still needs frames even when every eased
            // value has settled, otherwise the queue stalls with placeholders
            // on screen. A recent input request keeps the pacer warm as well,
            // so a touchpad stream does not start a thread per message.
            let warm = self.last_request.elapsed() < Duration::from_millis(200);
            if self.icon_inbox.is_empty() && !warm && !self.card_warm {
                self.stop_anim();
            }
        }
        self.invalidate();
    }

    // -----------------------------------------------------------------------

    pub fn handle(&mut self, msg: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
        match msg {
            WM_PAINT => {
                self.render();
                unsafe {
                    let _ = ValidateRect(Some(self.hwnd), None);
                }
                Some(LRESULT(0))
            }
            WM_ERASEBKGND => Some(LRESULT(1)),
            WM_SETCURSOR => {
                // The cursor must match what a click will do: I-beam on text
                // fields, hand on anything clickable, arrow on dead space.
                // Deriving it from `hit_test` (the same source hover and clicks
                // use) keeps the three from drifting apart.
                if (lparam.0 as u32 & 0xFFFF) == HTCLIENT {
                    let mut pt = POINT::default();
                    unsafe {
                        let _ = GetCursorPos(&mut pt);
                        let _ = ScreenToClient(self.hwnd, &mut pt);
                    }
                    let s = self.gfx.scale.max(0.5);
                    let (px, py) = (pt.x as f32 / s, pt.y as f32 / s);
                    let target = self.hit_test(px, py);
                    let id = match target {
                        Some((HIT_SEARCH_BOX, _)) | Some((HIT_SET_FIELD, _)) => IDC_IBEAM,
                        Some(_) => IDC_HAND,
                        None => IDC_ARROW,
                    };
                    unsafe {
                        if let Ok(c) = LoadCursorW(None, id) {
                            SetCursor(Some(c));
                        }
                    }
                    Some(LRESULT(1))
                } else {
                    None
                }
            }
            WM_TIMER => {
                if wparam.0 != TIMER_ID {
                    return None;
                }
                if self.focus_search {
                    self.caret_on = !self.caret_on;
                }
                self.sample_speeds();
                self.housekeeping();
                // Retries and any logo missed while the frame clock was idle
                // get another chance here; the call is throttled and does only
                // one hash lookup per visible card.
                self.queue_visible_icons();
                // Tooltips appear only after the pointer has settled on a
                // control, so crossing a button does not flash text.
                if self.hover_since.elapsed() >= Duration::from_millis(550) {
                    let tip = crate::contextmenu::tooltip(self, self.hover);
                    if tip != self.tooltip_text {
                        self.tooltip_text = tip;
                        self.invalidate();
                    }
                }
                // Avoid repainting every other page twice a second.
                if self.mode == Mode::Downloads || self.focus_search {
                    self.invalidate();
                }
                Some(LRESULT(0))
            }
            WM_CAPTURECHANGED => {
                // A modal, a shell drag or another window took the capture; the
                // button-press we were holding is no longer ours to resolve.
                self.press = None;
                None
            }
            WM_KILLFOCUS => {
                self.caret_on = false;
                self.invalidate();
                None
            }
            WM_ACTIVATEAPP => {
                // The user may have installed or removed something in another
                // window. A registry walk takes tens of milliseconds, so run
                // it off the UI thread — an Alt-Tab must never stutter.
                if wparam.0 != 0 && self.last_local_scan.elapsed() >= Duration::from_secs(2) {
                    self.background_local_scan();
                }
                None
            }
            WM_SETTINGCHANGE => {
                // Windows 11 lets the user flip the app theme from Settings
                // while we are running, and it rewrites the accent value when
                // the wallpaper-derived colour changes. Re-read both; a pinned
                // theme or the brand accent simply keeps what it had, and
                // `apply_theme` only repaints when the palette really moved.
                self.apply_theme();
                // The accessibility toggle can flip while the window is idle.
                // With the pacer stopped there is no other repaint, so without
                // this the settings hint stays stale until the next click even
                // though motion_profile() already switched to Reduced.
                let reduced = system_reduce_motion();
                let changed = reduced != self.system_reduced;
                self.system_reduced = reduced;
                if changed {
                    self.invalidate();
                }
                None
            }
            WM_SIZE => {
                // Sizes here are physical pixels. `render()` derives the DIP
                // size from the client rect + current scale; writing physical
                // pixels into width/height made every hit-test wrong after a
                // resize until a later repaint happened to correct it.
                let cw = (lparam.0 as u32) & 0xFFFF;
                let ch = ((lparam.0 as u32) >> 16) & 0xFFFF;
                if cw > 0 && ch > 0 {
                    self.gfx.resize(cw, ch);
                }
                self.invalidate();
                Some(LRESULT(0))
            }
            WM_DPICHANGED => {
                let dpi = (wparam.0 & 0xFFFF) as f32;
                self.gfx.set_dpi(dpi.max(96.0), dpi.max(96.0));
                // `set_dpi` may have dropped the logo cache (its pixel cap
                // follows the DPI); reload the visible ones from disk.
                self.queue_icons();
                if lparam.0 != 0 {
                    let r = lparam.0 as *const RECT;
                    unsafe {
                        let _ = SetWindowPos(
                            self.hwnd,
                            None,
                            (*r).left,
                            (*r).top,
                            (*r).right - (*r).left,
                            (*r).bottom - (*r).top,
                            SWP_NOZORDER | SWP_NOACTIVATE,
                        );
                    }
                }
                self.invalidate();
                Some(LRESULT(0))
            }
            WM_GETMINMAXINFO => {
                unsafe {
                    let mm = lparam.0 as *mut MINMAXINFO;
                    if !mm.is_null() {
                        let s = self.gfx.scale.max(1.0);
                        let mut min_w = (MIN_W as f32 * s).round() as i32;
                        let mut min_h = (MIN_H as f32 * s).round() as i32;
                        // On a 125 % panel the layout minimum can be wider
                        // than the screen itself, and a window that cannot
                        // shrink to fit leaves its right edge — the download
                        // and update buttons — off screen. Cap the floor at
                        // the work area so the window always fits.
                        let mon = MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST);
                        let mut mi = MONITORINFO {
                            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                            ..Default::default()
                        };
                        if GetMonitorInfoW(mon, &mut mi).as_bool() {
                            min_w = min_w.min(mi.rcWork.right - mi.rcWork.left);
                            min_h = min_h.min(mi.rcWork.bottom - mi.rcWork.top);
                        }
                        (*mm).ptMinTrackSize.x = min_w;
                        (*mm).ptMinTrackSize.y = min_h;
                    }
                }
                Some(LRESULT(0))
            }
            WM_LBUTTONDOWN => {
                let s = self.gfx.scale.max(0.5);
                let x = ((lparam.0 as u32) & 0xFFFF) as i16 as f32 / s;
                let y = (((lparam.0 as u32) >> 16) & 0xFFFF) as i16 as f32 / s;
                let target = self.hit_test(x, y);
                if target == Some((HIT_SCROLL_BAR, 0)) {
                    // The one control that has to react on the press: the
                    // thumb follows the pointer for as long as it is held.
                    self.hit(x, y);
                } else if let Some((id, i)) = target {
                    // Everything else waits. Arming the target and taking the
                    // capture means the release is delivered here even when the
                    // pointer ends up outside the window.
                    self.press = Some((id, i, x, y));
                    unsafe {
                        let _ = SetCapture(self.hwnd);
                    }
                }
                Some(LRESULT(0))
            }
            WM_LBUTTONUP => {
                let s = self.gfx.scale.max(0.5);
                let x = ((lparam.0 as u32) & 0xFFFF) as i16 as f32 / s;
                let y = (((lparam.0 as u32) >> 16) & 0xFFFF) as i16 as f32 / s;
                if self.scroll_drag.take().is_some() {
                    unsafe {
                        let _ = ReleaseCapture();
                    }
                    self.invalidate();
                    return Some(LRESULT(0));
                }
                if let Some((id, i, _, _)) = self.press.take() {
                    unsafe {
                        let _ = ReleaseCapture();
                    }
                    // Only a release over the control that was pressed counts.
                    // Pressing one button and letting go over its neighbour
                    // must not run either of them.
                    if self.hit_test(x, y) == Some((id, i)) {
                        self.hit(x, y);
                    }
                }
                Some(LRESULT(0))
            }
            WM_RBUTTONDOWN => {
                let s = self.gfx.scale.max(0.5);
                let x = ((lparam.0 as u32) & 0xFFFF) as i16 as f32 / s;
                let y = (((lparam.0 as u32) >> 16) & 0xFFFF) as i16 as f32 / s;
                crate::contextmenu::show(self, x, y);
                Some(LRESULT(0))
            }
            WM_MOUSEMOVE => {
                // Pointer motion means the user is not navigating by keyboard;
                // hide the ring without clearing the remembered stop, so the
                // next Tab continues from the same place.
                if self.focus_visible {
                    self.focus_visible = false;
                    self.invalidate();
                }
                let s = self.gfx.scale.max(0.5);
                let x = ((lparam.0 as u32) & 0xFFFF) as i16 as f32 / s;
                let y = (((lparam.0 as u32) >> 16) & 0xFFFF) as i16 as f32 / s;
                if let Some(grab) = self.scroll_drag {
                    let w = self.width as f32;
                    let h = self.height as f32;
                    let max = self.scroll_max as f32;
                    let (track, thumb) = Self::scrollbar_geometry(w, h, max, self.scroll_px());
                    let travel = (track.bottom - track.top - (thumb.bottom - thumb.top)).max(1.0);
                    let requested = (y - grab - track.top).clamp(0.0, travel);
                    self.set_scroll((requested / travel * max).round() as i32);
                    self.invalidate();
                    return Some(LRESULT(0));
                }
                let hover = self.hit_test(x, y);
                if hover != self.hover {
                    self.hover = hover;
                    self.hover_since = Instant::now();
                    self.tooltip_text = None;
                    // A newly hovered control fades its tint in from zero; the
                    // previous one disappears instantly, which reads as the
                    // highlight moving with the pointer.
                    self.hover_anim.snap(0.0);
                    if hover.is_some() {
                        self.hover_anim.set(1.0);
                    }
                    self.start_anim();
                    self.invalidate();
                }
                Some(LRESULT(0))
            }
            WM_MOUSEWHEEL => {
                let delta = ((wparam.0 >> 16) & 0xFFFF) as i16 as i32;
                // Mouse input synthesized from touch / pointer input (precision
                // touchpad panning) carries the 0xFF515700 signature in
                // GetMessageExtraInfo; a physical wheel never does. Judging by
                // the source — not just the delta — keeps a fast touchpad flick
                // that happens to emit an exact ±120 on the 1:1 path instead
                // of momentum.
                let extra = unsafe { GetMessageExtraInfo() }.0 as usize;
                let from_touch = (extra & 0xFF51_5700) == 0xFF51_5700;
                // Non-injected fractional deltas still take the 1:1 path as a
                // fallback for touchpads that never carry the signature.
                let smooth = from_touch || !Self::delta_is_notch(delta);
                // Over the sidebar the wheel scrolls the category list, not the
                // page behind it. The lparam of a wheel message is in screen
                // coordinates, hence the conversion.
                let mut pt = POINT::default();
                unsafe {
                    let _ = GetCursorPos(&mut pt);
                    let _ = ScreenToClient(self.hwnd, &mut pt);
                }
                let s = self.gfx.scale.max(0.5);
                let over_nav = pt.x as f32 / s < NAV_W
                    && pt.y as f32 / s >= TOP_H
                    && pt.y as f32 / s <= self.height as f32 - STATUS_H - 40.0;
                if over_nav && self.nav_scroll_max > 0.0 {
                    let step = (delta as f32 / 120.0) * NAV_WHEEL_STEP;
                    let v = (self.nav_scroll_target - step).clamp(0.0, self.nav_scroll_max);
                    self.nav_scroll_target = v;
                    if smooth {
                        // Same contract as the content list: follow immediately,
                        // and take over from any pending glide.
                        self.nav_glide = None;
                        self.nav_scroll = v;
                    } else {
                        let dist = v - self.nav_scroll;
                        if dist.abs() > 0.25 {
                            self.nav_glide = Some(Glide::for_dist(self.nav_scroll, dist));
                            self.start_anim();
                        }
                    }
                    self.request_frame();
                    return Some(LRESULT(0));
                }
                // The raw delta is handed over whole: touchpad fractions are
                // scaled inside `scroll_by`, mouse notches are measured in
                // full notches so each one carries its own impulse. Keeping
                // the float (no rounding) is what lets a small touchpad notch
                // still move the list instead of collapsing to zero.
                self.scroll_by(-(delta as f32), smooth);
                self.request_frame();
                Some(LRESULT(0))
            }
            WM_CHAR => {
                if self.focus_search || self.field.is_some() {
                    let c = (wparam.0 & 0xFFFF) as u16;
                    if (0xD800..=0xDBFF).contains(&c) {
                        self.high_surrogate = Some(c);
                    } else if (0xDC00..=0xDFFF).contains(&c) {
                        if let Some(hi) = self.high_surrogate.take() {
                            self.typed_text(&String::from_utf16_lossy(&[hi, c]));
                        }
                    } else if c >= 0x20 && c != 0x7F {
                        self.high_surrogate = None;
                        self.typed_text(&String::from_utf16_lossy(&[c]));
                    }
                }
                Some(LRESULT(0))
            }
            WM_KEYDOWN => {
                let key = wparam.0;
                let ctrl = unsafe { GetKeyState(VK_CONTROL.0 as i32) } < 0;
                let shift = unsafe { GetKeyState(VK_SHIFT.0 as i32) } < 0;
                // Tab walks the page's controls. It is handled before the
                // search box so a focused field can be left with the same key
                // every other Windows app uses.
                if key == 9 {
                    self.move_focus(if shift { -1 } else { 1 });
                    return Some(LRESULT(0));
                }
                if self.focus_visible && !self.focus_search && self.field.is_none() {
                    match key {
                        // Enter and Space press the focused control, the way
                        // they press a focused button everywhere else.
                        13 | 32 => {
                            self.activate_focused();
                            return Some(LRESULT(0));
                        }
                        27 => {
                            self.focus = None;
                            self.focus_visible = false;
                            self.invalidate();
                            return Some(LRESULT(0));
                        }
                        _ => {}
                    }
                }
                if self.focus_search {
                    match key {
                        8 => self.search_backspace(),
                        46 => self.search_delete(),
                        37 => self.search_move(-1),
                        39 => self.search_move(1),
                        36 => self.search_move_edge(false),
                        35 => self.search_move_edge(true),
                        13 => self.do_search(),
                        65 if ctrl => {
                            self.search_select_all = true;
                            self.invalidate();
                        }
                        27 => {
                            // Esc leaves search entirely. Clearing the buffer
                            // matters: leaving text in a box while the page
                            // below shows the whole catalog reads as a bug.
                            self.search.clear();
                            self.search_caret = 0;
                            self.search_select_all = false;
                            if self.search_preview {
                                self.search_preview = false;
                                // Return to the page the search was typed
                                // over (推荐, or the active category) through
                                // the sidebar's own path: rows, title and
                                // highlight stay in agreement, and the epoch
                                // bump retires any in-flight search reply.
                                self.select_nav(self.active_nav);
                            }
                            self.blur_search();
                            self.invalidate();
                        }
                        86 if ctrl => self.paste_text(),
                        _ => {}
                    }
                    return Some(LRESULT(0));
                }
                if self.field_key(key) {
                    return Some(LRESULT(0));
                }
                // Ctrl+F reaches the search box from anywhere in the catalog,
                // which is the shortcut every browser and store uses.
                if ctrl && key == 70 && matches!(self.mode, Mode::Browse | Mode::Detail) {
                    self.focus_search = true;
                    self.caret_on = true;
                    self.invalidate();
                    return Some(LRESULT(0));
                }
                // Page navigation shares the wheel's eased target, so a long
                // list glides to the requested place instead of teleporting.
                match key {
                    36 => {
                        self.scroll_to(0); // Home
                        return Some(LRESULT(0));
                    }
                    35 => {
                        let max = self.max_scroll(); // End
                        self.scroll_to(max);
                        return Some(LRESULT(0));
                    }
                    33 => {
                        let base = self.scroll_target.round() as i32; // PageUp
                        self.scroll_to(base - 480);
                        return Some(LRESULT(0));
                    }
                    34 => {
                        let base = self.scroll_target.round() as i32; // PageDown
                        self.scroll_to(base + 480);
                        return Some(LRESULT(0));
                    }
                    _ => {}
                }
                if key == 27 {
                    // Leaving a page must also release its text field: a stale
                    // `field` keeps swallowing WM_CHAR/arrow keys on pages
                    // that have no input, and Enter would still commit a
                    // custom source the user is no longer looking at.
                    self.field = None;
                    self.high_surrogate = None;
                    self.back_to_browse();
                    if self
                        .nav
                        .get(self.active_nav)
                        .is_some_and(|n| n.kind != NavKind::Browse)
                    {
                        self.active_nav = 0;
                    }
                    self.blur_search();
                    // Utility pages enter with a slide; leaving via the
                    // keyboard should not be the one path that snaps.
                    self.bump_page();
                    return Some(LRESULT(0));
                }
                None
            }
            WM_APP_FRAME => {
                let started = Instant::now();
                if self.frame_probe {
                    let gap = self.last_step.elapsed().as_secs_f32() * 1000.0;
                    self.last_step = Instant::now();
                    self.gap_max = self.gap_max.max(gap);
                    if gap > 8.0 {
                        self.gap_hits += 1;
                    }
                }
                self.step_frame();
                // Paint inside the frame instead of letting WM_PAINT queue up
                // behind other input: at 240 Hz a deferred paint lands a whole
                // vblank late and turns smooth motion into judder. Only after
                // the paint is done does the slot free up for the next frame,
                // which is what keeps the pacer honest on a slow GPU.
                unsafe {
                    let _ = UpdateWindow(self.hwnd);
                }
                self.note_frame(started.elapsed());
                // `fetch_update` was renamed to `try_update` in Rust 1.100 and
                // the old name is deprecated, which fails the -D warnings gate.
                let _ = FRAME_PENDING.try_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
                    Some(v.saturating_sub(1))
                });
                Some(LRESULT(0))
            }
            WM_APP_DATA
            | WM_APP_LIST
            | WM_APP_FALLBACK
            | WM_APP_ICON
            | WM_APP_LIB_ICON
            | WM_APP_SHELF
            | WM_APP_REPAIR
            | WM_APP_DETAIL
            | WM_APP_STATUS
            | WM_APP_DL_PROGRESS
            | WM_APP_DL_DONE
            | WM_APP_UPDATE_PROGRESS
            | WM_APP_UPDATE_DONE
            | WM_APP_INSTALL_DONE
            | WM_APP_INSTALL_STARTED
            | WM_APP_SELFUPDATE
            | WM_APP_LOCAL_SCAN => {
                self.on_payload(msg, lparam);
                Some(LRESULT(0))
            }
            _ => None,
        }
    }

    pub(super) fn on_payload(&mut self, msg: u32, lparam: LPARAM) {
        if lparam.0 == 0 {
            return;
        }
        let p = unsafe { *Box::from_raw(lparam.0 as *mut Payload) };
        match (msg, p) {
            (WM_APP_DATA, Payload::Data(Ok((token, classes, apps)), epoch)) => {
                if epoch != DATA_EPOCH.load(Ordering::SeqCst) {
                    net::log(&format!("DATA stale epoch={} dropped", epoch));
                    return;
                }
                net::log(&format!(
                    "DATA ok classes={} apps={}",
                    classes.len(),
                    apps.len()
                ));
                let apps = self.preserve_async_shelves(apps);
                let n = apps.len();
                self.load_error = None;
                self.token = token;
                self.load_nav();
                // The catalog already probed and repaired every third-party
                // link on its worker thread, so what arrives here is usable
                // as-is (and still round-robin mixed).
                self.update_catalog = apps.clone();
                // A fresh catalog carries new version numbers. Re-match the
                // registry snapshot we already walked, so an app installed a
                // minute ago (or a row that just published a build) appears in
                // the update list without the user opening that page.
                let snap = self.inventory.apps().to_vec();
                if !snap.is_empty() {
                    self.set_local_snapshot(snap);
                }
                self.home = apps.clone();
                // On a warm start the cache is already on screen and the user
                // may have moved on to a category, a search or a detail page.
                // Their view wins: only the landing page is replaced in place,
                // everything else just gets the fresher catalog underneath.
                let on_home =
                    self.active_nav == 0 && self.mode == Mode::Browse && self.search.is_empty();
                if on_home {
                    self.set_apps(apps, "推荐应用");
                    // Cold start without a cache: this is the first real list.
                    // On a warm start the cache already restored the offset;
                    // the user may have scrolled since, so leave it alone.
                    if !CACHE_WARM.load(Ordering::Relaxed) {
                        let max = self.max_scroll();
                        let saved = self.saved_scroll[0];
                        self.set_scroll(saved.clamp(0, max));
                    }
                } else if self.search_preview {
                    // The preview is derived from `home`, so it has to be
                    // recomputed against the catalog that just arrived.
                    // Recomputing the source chips instead would label the
                    // filtered rows with counts for all 852 apps.
                    self.preview_search();
                } else {
                    self.recompute_sources();
                    self.status = format!("目录已刷新 · 共 {} 款应用", n);
                    self.invalidate();
                }
                // A fresh catalog is the most visible change in the app; let
                // its rows arrive in the same wave as a page change.
                self.entry_anim.snap(0.0);
                self.entry_anim.set(1.0);
                self.start_anim();
                // A category may have been opened (or restored from view.json)
                // before the token arrived. Now that online requests work,
                // fill that page in without disturbing the local rows or the
                // scroll position the user is already looking at.
                if !self.loading
                    && self.active_nav != 0
                    && self.mode == Mode::Browse
                    && self.search.is_empty()
                {
                    let scroll = self.scroll;
                    self.select_nav(self.active_nav);
                    let max = self.max_scroll();
                    self.set_scroll(scroll.min(max));
                }
            }
            (WM_APP_REPAIR, Payload::Repair(apps, epoch)) => {
                if epoch != DATA_EPOCH.load(Ordering::SeqCst) {
                    net::log(&format!("REPAIR stale epoch={} dropped", epoch));
                    return;
                }
                let apps = self.preserve_async_shelves(apps);
                let n = apps.len();
                self.update_catalog = apps.clone();
                let snap = self.inventory.apps().to_vec();
                if !snap.is_empty() {
                    self.set_local_snapshot(snap);
                }
                self.home = apps.clone();
                let on_home =
                    self.active_nav == 0 && self.mode == Mode::Browse && self.search.is_empty();
                if on_home {
                    let scroll = self.scroll;
                    let max = self.max_scroll();
                    self.set_apps(apps, "推荐应用");
                    self.set_scroll(scroll.min(max));
                } else if self.search_preview {
                    self.preview_search();
                } else {
                    self.recompute_sources();
                }
                self.status = format!("下载地址已校验 · 共 {} 款应用", n);
                self.invalidate();
            }
            (WM_APP_DATA, Payload::Data(Err(e), epoch)) => {
                if epoch != DATA_EPOCH.load(Ordering::SeqCst) {
                    net::log(&format!("DATA stale error epoch={} dropped", epoch));
                    return;
                }
                net::log(&format!("DATA err {}", e));
                self.loading = false;
                // With a cached catalog on screen a refresh failure is a
                // footnote, not a dead store: keep the rows, say what happened.
                // With no rows at all, the empty state offers a retry button.
                self.load_error = if self.catalog_all.is_empty() {
                    Some(e.clone())
                } else {
                    None
                };
                self.status = if self.catalog_all.is_empty() {
                    format!("连接失败：{}（可在下方重试）", e)
                } else {
                    format!("后台刷新失败（{}），正在显示本地缓存目录", e)
                };
                self.invalidate();
            }
            (WM_APP_FALLBACK, Payload::Fallback { id, url }) => {
                self.on_fallback(id, url);
            }
            (WM_APP_LIST, Payload::List(Ok((apps, title)), epoch)) => {
                if list_reply_applies(self.list_epoch, epoch, self.mode) {
                    self.load_error = None;
                    // The same page is already on screen when the local rows
                    // were painted first: keep the offset the user scrolled to
                    // and skip the entry animation, so filling in the rest
                    // does not look like a reload.
                    let filling = self.list_title == title && !self.apps.is_empty();
                    let saved = self.scroll;
                    self.set_apps_opts(apps, &title, !filling);
                    if filling {
                        let max = self.max_scroll();
                        self.set_scroll(saved.min(max));
                    }
                } else {
                    net::log(&format!(
                        "LIST stale reply title={:?} epoch={} current={} mode={:?} dropped",
                        title, epoch, self.list_epoch, self.mode
                    ));
                }
            }
            (WM_APP_LIST, Payload::List(Err(e), epoch)) => {
                if list_reply_applies(self.list_epoch, epoch, self.mode) {
                    self.loading = false;
                    // Never leave the previous search's rows on screen: a
                    // failed query showing results reads as "search worked".
                    self.apps.clear();
                    self.card_texts.clear();
                    self.card_local.clear();
                    self.load_error = Some(e.clone());
                    self.status = format!("加载失败：{}", e);
                    self.invalidate();
                } else {
                    net::log(&format!(
                        "LIST stale error epoch={} current={} mode={:?} dropped: {}",
                        epoch, self.list_epoch, self.mode, e
                    ));
                }
            }
            (WM_APP_ICON, Payload::IconBatch(items)) => {
                // Queue only: the GPU upload happens on the next frame, inside
                // `pump_icon_inbox`, so a batch never blocks the input loop.
                let n = items.len();
                let mut ok = 0;
                for (key, px) in items {
                    self.pending_icons.remove(&key);
                    match px {
                        Some(px) => {
                            ok += 1;
                            self.icon_inbox.push_back((key, px));
                        }
                        // Dead link or undecodable image. Retry soon after a
                        // transient failure (a 120-request burst can meet a
                        // proxy hiccup); give up after the third try so a
                        // permanently dead URL is not fetched forever.
                        None => {
                            let attempts = self.icon_retry.get(&key).map_or(0, |(n, _)| *n) + 1;
                            match icon_retry_delay(attempts) {
                                Some(delay) => {
                                    self.icon_retry
                                        .insert(key, (attempts, Instant::now() + delay));
                                }
                                None => {
                                    self.icon_retry.remove(&key);
                                    self.icon_failed.insert(key);
                                }
                            }
                        }
                    }
                }
                if self.icon_probe {
                    net::log(&format!(
                        "ICONB n={} ok={} inbox={}",
                        n,
                        ok,
                        self.icon_inbox.len()
                    ));
                }
                if !self.icon_inbox.is_empty() {
                    self.request_frame();
                }
            }
            (WM_APP_SHELF, Payload::Shelf(source, rows)) => {
                self.merge_shelf(&source, rows);
            }
            (WM_APP_SHELF, Payload::ShelfPrune(source, rows)) => {
                self.prune_source_shelf(&source, &rows);
            }
            (WM_APP_LIB_ICON, Payload::LibIcons(items)) => {
                // The pixels join the same upload queue as the store logos, so
                // a hundred icons cost 1.5 ms per frame instead of one long
                // stall while the user is trying to scroll the list.
                let mut ok = 0;
                for (key, px) in items {
                    match px {
                        Some(px) => {
                            ok += 1;
                            self.icon_inbox.push_back((key, px));
                        }
                        None => {
                            self.lib_icon_failed.insert(key);
                        }
                    }
                }
                if std::env::var_os("ALLSTORE_ICON_LOG").is_some() {
                    net::log(&format!(
                        "LIBICON ok={} failed={}",
                        ok,
                        self.lib_icon_failed.len()
                    ));
                }
                if !self.icon_inbox.is_empty() {
                    self.request_frame();
                }
            }
            (WM_APP_DETAIL, Payload::Detail(Ok(d), epoch)) => {
                if epoch == self.detail_epoch {
                    self.detail_extra = Some(d);
                    self.invalidate_detail_layout();
                    self.invalidate();
                }
            }
            (WM_APP_DETAIL, Payload::Detail(Err(e), epoch)) => {
                if epoch == self.detail_epoch {
                    net::log(&format!("DETAIL err {}", e));
                    self.status = format!("简介加载失败：{}", e);
                    self.invalidate();
                }
            }
            (WM_APP_STATUS, Payload::Status(s)) => {
                self.status = s;
                self.invalidate();
            }
            (
                WM_APP_DL_PROGRESS,
                Payload::DlProgress {
                    id,
                    done,
                    total,
                    speed,
                    disk,
                },
            ) => self.on_dl_progress(id, done, total, speed, disk),
            (WM_APP_DL_DONE, Payload::DlDone { id, result }) => self.on_dl_done(id, result),
            (WM_APP_UPDATE_PROGRESS, Payload::UpdateProgress(d, t)) => {
                self.on_update_progress(d, t)
            }
            (WM_APP_UPDATE_DONE, Payload::UpdateDone(r)) => self.on_update_done(r),
            (WM_APP_INSTALL_DONE, Payload::InstallDone) => self.on_install_done(),
            (
                WM_APP_INSTALL_STARTED,
                Payload::InstallStarted {
                    id,
                    name,
                    handle,
                    error,
                    validation_failed,
                },
            ) => self.on_install_started(id, name, handle, error, validation_failed),
            (WM_APP_SELFUPDATE, Payload::SelfUpdate(r)) => self.on_self_update(r),
            (WM_APP_LOCAL_SCAN, Payload::LocalScan(snap)) => {
                LOCAL_SCAN_BUSY.store(false, Ordering::Release);
                let changed = self.set_local_snapshot(snap);
                // An MSIX row handed to the Store flips to 打开 the moment the
                // package shows up in the repository — no refresh, no restart.
                if let Some((name, _, _)) = self.store_watch.clone()
                    && self
                        .inventory
                        .status(&name, None)
                        .is_some_and(|i| matches!(i.launch, Some(Launch::Store(_))))
                {
                    self.store_watch = None;
                    self.status = format!("「{}」已安装完成  ·  现在可以直接打开", name);
                    crate::toast::notify("安装完成", &format!("{} 已通过微软商店安装", name));
                    self.invalidate();
                }
                if changed && self.mode == Mode::Updates && !self.update_checking {
                    self.status = format!(
                        "本机版本已更新  ·  现有 {} 个可更新应用",
                        self.updates.len()
                    );
                }
                if changed {
                    self.invalidate();
                }
            }
            _ => {}
        }
    }

    /// Registry walk on a worker thread. `LOCAL_SCAN_BUSY` keeps activation
    /// bursts, installer exits and the watchdog from stacking walks.
    pub(crate) fn background_local_scan(&mut self) {
        if LOCAL_SCAN_BUSY.swap(true, Ordering::AcqRel) {
            return;
        }
        let h = self.hwnd_usize();
        std::thread::spawn(move || {
            // The package repository is refreshed first: `set_local_snapshot`
            // pairs the fresh registry walk with `appx::cached()`, so a Store
            // app installed a second ago is already visible there.
            crate::appx::scan();
            let snap = crate::installed::scan();
            post(h, WM_APP_LOCAL_SCAN, Payload::LocalScan(snap));
        });
    }

    /// Slow upkeep on the 500 ms clock. The update list has to stay true while
    /// the window sits open: an app installed from Explorer belongs in it, and
    /// an app whose installer just finished does not.
    /// Mirror the update count onto the desktop shortcut and the taskbar
    /// overlay. Driven by the 500 ms tick rather than the five places that
    /// assign `updates`: a finished check, an install, a background rescan and
    /// the startup cache load all converge here, and the compare is one usize.
    pub(super) fn sync_badge(&mut self) {
        let n = self.updates.len() as u32;
        if n == self.badge_count {
            return;
        }
        self.badge_count = n;
        let Ok(exe) = std::env::current_exe() else {
            return;
        };
        let overlay = if n == 0 {
            badge::install(0, None, &exe);
            None
        } else {
            match badge::build(n, BRAND_ICON_PNG) {
                Some(art) => {
                    badge::install(n, Some(&art.ico), &exe);
                    art.overlay
                }
                // No artwork means no badge; leaving the shortcut untouched is
                // better than pointing it at a broken icon.
                None => return,
            }
        };
        if let Some(tb) = &self.taskbar {
            badge::set_overlay(tb, self.hwnd, overlay, n);
        }
        if let Some(old) = std::mem::replace(&mut self.badge_hicon, overlay) {
            badge::destroy_icon(old);
        }
    }

    pub(super) fn housekeeping(&mut self) {
        self.sync_badge();
        if self.last_net_probe.elapsed() >= NET_PROBE_EVERY {
            self.last_net_probe = Instant::now();
            let now_online = crate::net::online();
            if now_online != self.online {
                self.online = now_online;
                // Wi-Fi coming back is exactly the moment a stale list is
                // worth refreshing, and the moment the user expects it to be.
                if now_online {
                    self.status = "网络已恢复  ·  正在检查更新…".into();
                    self.start_update_check_quiet();
                } else {
                    self.status = "网络已断开  ·  继续显示上次缓存的目录".into();
                }
                self.invalidate();
            }
        }
        if self
            .followup_scans
            .front()
            .is_some_and(|t| Instant::now() >= *t)
        {
            self.followup_scans.pop_front();
            self.background_local_scan();
        }
        // The Store installs MSIX rows on its own clock. Once the user handed
        // one over, re-read the package repository until it lands (the scan
        // posts back and repaints the card) or the ten-minute window closes.
        if let Some((_, deadline, next)) = self.store_watch.clone() {
            if Instant::now() >= deadline {
                self.store_watch = None;
            } else if Instant::now() >= next {
                if let Some((name, deadline, _)) = self.store_watch.clone() {
                    self.store_watch = Some((name, deadline, Instant::now() + STORE_WATCH_EVERY));
                }
                self.background_local_scan();
            }
        }
        if self.last_local_scan.elapsed() >= LOCAL_SCAN_EVERY {
            self.background_local_scan();
        }
        let stale = self.update_checked_at == 0
            || update::now().saturating_sub(self.update_checked_at) > CATALOG_MAX_AGE;
        if stale
            && self.online
            && !self.update_checking
            && !self.token.is_empty()
            && self.last_check_attempt.elapsed() >= CHECK_RETRY_AFTER
        {
            self.start_update_check_quiet();
        }
    }
}

pub unsafe extern "system" fn wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA);
    if ptr == 0 {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let st = &mut *(ptr as *mut AppState);
    if msg == WM_DESTROY {
        // Remember the window rectangle so the next launch reopens where the
        // user left it, the way every other Windows app behaves.
        let mut wp = WINDOWPLACEMENT {
            length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        if GetWindowPlacement(hwnd, &mut wp).is_ok() {
            let r = wp.rcNormalPosition;
            crate::persist::save_window(crate::persist::WindowPlacement {
                x: r.left,
                y: r.top,
                w: r.right - r.left,
                h: r.bottom - r.top,
                maximized: wp.showCmd as i32 == SW_SHOWMAXIMIZED.0,
            });
        }
        st.save_view();
        let _ = Box::from_raw(ptr as *mut AppState);
        let _ = SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        PostQuitMessage(0);
        return LRESULT(0);
    }
    let started = std::time::Instant::now();
    let out = st
        .handle(msg, wparam, lparam)
        .unwrap_or_else(|| DefWindowProcW(hwnd, msg, wparam, lparam));
    // Opt-in slow-message log: input work happens on this thread, so a click
    // that walks 850 rows shows up here as one long message, not as a slow
    // frame. Anything over 4 ms is worth naming.
    if st.frame_probe {
        let ms = started.elapsed().as_secs_f32() * 1000.0;
        if ms >= 4.0 {
            net::log(&format!("SLOWMSG msg=0x{:04X} {:.2}ms", msg, ms));
        }
    }
    out
}
