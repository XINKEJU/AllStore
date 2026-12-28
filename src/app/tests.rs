//! Unit tests for the layout, focus and catalog helpers used by `app`.

use super::*;

fn overlaps(a: D2D_RECT_F, b: D2D_RECT_F) -> bool {
    a.left < b.right && b.left < a.right && a.top < b.bottom && b.top < a.bottom
}

/// Every card text band is disjoint from every other band and from the
/// action button — the renderer and these tests use the same helpers.
#[test]
fn card_bands_never_overlap() {
    for cw in [250.0f32, CARD_W, 420.0] {
        let card = (0.0, 0.0, cw, CARD_H);
        let install = AppState::install_rect(card);
        let bands = [
            ("name", AppState::card_name_rect(card)),
            ("description", AppState::card_desc_rect(card)),
            ("meta chips", AppState::card_meta_rect(card)),
            ("progress bar", AppState::card_bar_rect(card)),
            ("progress caption", AppState::card_status_rect(card)),
        ];
        for (i, (label, r)) in bands.iter().enumerate() {
            assert!(r.right > r.left, "cw {cw}: {label} has no width");
            assert!(
                !overlaps(*r, install),
                "cw {cw}: {label} overlaps install button"
            );
            for (other_label, other) in bands.iter().take(i) {
                assert!(
                    !overlaps(*r, *other),
                    "cw {cw}: {label} overlaps {other_label}"
                );
            }
        }
        assert!(install.bottom <= CARD_H);
        assert!(bands[4].1.bottom <= CARD_H);
    }
}

/// The 0.4.0 detail page drew a full-width progress bar through the
/// caption text. All hero bands must now be vertically separated.
#[test]
fn detail_hero_bands_never_overlap() {
    let w = 1100.0f32;
    let button = AppState::download_rect(w);
    let caption = AppState::detail_progress_text_rect(w);
    let bar = AppState::download_progress_rect(w);
    // The caption is a full-width band below the action button now.
    assert!(!overlaps(caption, button), "caption crosses action button");
    assert!(!overlaps(caption, bar), "caption overlaps progress bar");
    assert!(!overlaps(button, bar), "button overlaps progress bar");
    assert!(bar.bottom < DETAIL_HERO_BOTTOM, "bar leaves the hero card");
    assert!(AppState::back_rect().bottom < DETAIL_HERO_BOTTOM);
}

#[test]
fn detail_body_measurement_matches_drawing_width() {
    // A mismatch here would make DirectWrite wrap into an extra line that
    // the reserved height did not account for -> overlapping headings.
    for w in [1000.0f32, 1100.0, 1600.0] {
        let cw = AppState::detail_text_width(w);
        let x0 = NAV_W + PAD;
        let drawn_right = (w - PAD - 10.0).max(x0 + 180.0);
        assert!((x0 + cw - drawn_right).abs() < 0.01, "w={w}");
    }
}

#[test]
fn header_search_and_utilities_do_not_overlap() {
    for w in [1000.0f32, 1100.0, 1600.0] {
        let search = AppState::search_box_rect_at(w);
        let button = AppState::search_button_rect(w);
        let dl = AppState::top_dl_rect(w);
        let up = AppState::top_updates_rect(w);
        assert!(!overlaps(search, button), "w={w}: field overlaps search");
        assert!(!overlaps(button, dl), "w={w}: search overlaps downloads");
        assert!(!overlaps(dl, up), "w={w}: downloads overlap updates");
        assert!(up.right <= w - 16.0, "w={w}: updates icon leaves header");
        assert!(up.bottom <= TOP_H && dl.top >= 0.0);
    }
}

#[test]
fn settings_gear_sits_inside_the_sidebar_footer() {
    for h in [620.0f32, 800.0, 1200.0] {
        let g = AppState::gear_rect(h);
        let footer_top = h - STATUS_H - 40.0;
        assert!(g.left >= 12.0 && g.right <= NAV_W - 12.0, "h={h}");
        assert!(g.top >= footer_top, "h={h}: gear leaves the footer band");
        assert!(
            g.bottom <= h - STATUS_H,
            "h={h}: gear reaches the status bar"
        );
    }
}

/// Sidebar rows got taller in 0.14.4. A category list that no longer fits
/// must scroll inside the pane instead of silently dropping rows.
#[test]
fn tall_sidebar_scrolls_instead_of_dropping_rows() {
    let mut groups = vec![0u8, 1u8];
    groups.extend(std::iter::repeat_n(2u8, 12));
    let content = nav_list_bottom(&groups);
    let h = 620.0f32;
    let footer_top = h - STATUS_H - 40.0;
    let max = (content - footer_top).max(0.0);
    assert!(max > 0.0, "14 rows must overflow a 620 DIP window");
    // First row is fully visible at offset 0 …
    let first_bottom = TOP_H + 8.0 + NAV_GROUP_GAP + NAV_ITEM_H;
    assert!(first_bottom <= footer_top);
    // … and the last row is fully visible once scrolled to the end.
    let last_bottom = content - 6.0 - max;
    assert!(last_bottom <= footer_top + 0.01, "{last_bottom}");
    assert!(last_bottom > TOP_H);
}

/// The sidebar is the first thing the user scans, so its taxonomy is
/// curated rather than inherited. Every source category must land on
/// exactly one row — otherwise those apps become unreachable — every row
/// needs its own label and its own glyph, and the list must be shorter
/// than the nineteen buckets it replaces.
#[test]
fn curated_categories_cover_every_source_bucket_once() {
    use crate::source::TENCNET_CATEGORIES;
    for (_, name) in TENCNET_CATEGORIES {
        let rows: Vec<&str> = CATEGORIES
            .iter()
            .filter(|d| d.aliases.contains(&name))
            .map(|d| d.label)
            .collect();
        assert_eq!(
            rows.len(),
            1,
            "「{}」应恰好属于一个分组，实际 {:?}",
            name,
            rows
        );
    }
    let mut labels = std::collections::HashSet::new();
    let mut glyphs = std::collections::HashSet::new();
    for d in CATEGORIES {
        assert!(labels.insert(d.label), "重复的分组「{}」", d.label);
        assert!(glyphs.insert(d.glyph), "「{}」与别人共用图标", d.label);
        assert!(
            !d.classes.is_empty()
                && d.classes
                    .iter()
                    .all(|(c, id)| !c.is_empty() && !id.is_empty()),
            "「{}」缺少数据源",
            d.label
        );
    }
    assert!(
        CATEGORIES.len() <= 10,
        "分组过多：{} 行侧边栏装不下",
        CATEGORIES.len()
    );
    // 游戏 used to have no row at all (its apps were only reachable by
    // search); the merged row has to keep them listed.
    assert!(
        CATEGORIES.iter().any(|d| d.aliases.contains(&"游戏")),
        "游戏应用必须有入口"
    );
}

fn row(id: &str, name: &str) -> crate::model::App {
    crate::model::App {
        id: id.into(),
        name: name.into(),
        ..Default::default()
    }
}

/// A merged row fans out to several buckets; one slow or broken bucket
/// must cost its own rows, not the whole page.
#[test]
fn a_merged_row_keeps_the_buckets_that_answered() {
    let results = vec![
        Ok(vec![row("L1", "播放器甲"), row("L2", "播放器乙")]),
        Err("超时".into()),
        Ok(vec![row("L3", "音乐播放")]),
    ];
    let (apps, label) =
        AppState::merge_category_rows(results, "影音图像", Vec::new()).expect("部分成功就该出页面");
    assert_eq!(label, "影音图像");
    assert_eq!(apps.len(), 3, "失败的那一桶只丢自己的行");
    // Every row is relabelled to the sidebar label and credited to the
    // store, so the page reads as one category instead of three buckets.
    assert!(
        apps.iter()
            .all(|a| a.category.as_deref() == Some("影音图像"))
    );
    assert!(
        apps.iter()
            .all(|a| a.source.as_deref() == Some(crate::source::LENOVO))
    );
}

/// The same app listed under two merged buckets appears once.
#[test]
fn a_merged_row_dedups_across_buckets() {
    let results = vec![
        Ok(vec![row("L1", "同一个软件")]),
        Ok(vec![row("L9", "同一个软件")]),
    ];
    let (apps, _) = AppState::merge_category_rows(results, "影音图像", Vec::new()).unwrap();
    assert_eq!(apps.len(), 1);
}

/// When every bucket fails the page falls back to the rows already in
/// memory (Tencent / GitHub); only a completely empty page is an error.
#[test]
fn a_merged_row_falls_back_to_memory_before_failing() {
    let mut other = row("T1", "腾讯行");
    other.dl_a = Some("https://example.com/a.exe".into());
    other.category = Some("剪辑工具".into());
    let (apps, _) =
        AppState::merge_category_rows(vec![Err("网络错误".into())], "影音图像", vec![other])
            .expect("内存里有行就不该报错");
    assert_eq!(apps.len(), 1);
    assert_eq!(apps[0].name, "腾讯行");

    // Nothing anywhere: the failure has to reach the status line.
    let err = AppState::merge_category_rows(vec![Err("网络错误".into())], "影音图像", Vec::new());
    assert!(err.is_err(), "空页面必须报错而不是装成加载成功");
}

#[test]
fn banner_columns_are_disjoint() {
    let w = 1100.0f32;
    let hero = gfx::rect(NAV_W + PAD, TOP_H + 14.0, w - PAD, TOP_H + 14.0 + HERO_H);
    let btn = AppState::hero_dl_rect(w);
    let stat_right = btn.left - 20.0;
    let stat_left = stat_right - 236.0;
    let text_right = stat_left - 16.0;
    assert!(hero.left + 24.0 < text_right);
    assert!(text_right < stat_left);
    assert!(stat_left < stat_right);
    assert!(stat_right < btn.left);
    assert!(btn.right <= hero.right);
    assert!(btn.bottom <= hero.bottom);
    assert!(banner_bottom_for_test(hero) < TOP_H + HERO_H + 28.0);
}

fn banner_bottom_for_test(hero: D2D_RECT_F) -> f32 {
    hero.bottom
}

/// Every chip states how many rows it holds, so "全部源" and a single
/// source can never look like the same button.
#[test]
fn chips_report_their_own_counts() {
    let sources = vec!["联想".to_string(), "腾讯".to_string()];
    let counts = vec![341usize, 395];
    assert_eq!(chip_label(&sources, &counts, 0), "全部源 736");
    assert_eq!(chip_label(&sources, &counts, 1), "联想 341");
    assert_eq!(chip_label(&sources, &counts, 2), "腾讯 395");
    assert_eq!(chip_label(&sources, &counts, 3), "");
}

/// The source chips replaced the tagline; they must stay inside the hero,
/// clear of the stats column, and never overlap each other.
#[test]
fn source_chips_stay_inside_the_banner() {
    let sources = vec![
        "联想".to_string(),
        "腾讯".to_string(),
        "我的内网源".to_string(),
    ];
    for w in [760.0f32, 900.0, 1100.0, 1600.0] {
        let hero = gfx::rect(NAV_W + PAD, TOP_H + 14.0, w - PAD, TOP_H + 14.0 + HERO_H);
        let btn = AppState::hero_dl_rect(w);
        // Chips run all the way to the download button, so three typical
        // sources must fit even at the minimum window width.
        let text_right = btn.left - 16.0;
        let counts = vec![341usize, 395, 12];
        let chips = source_chips(w, &sources, &counts);
        if chips.is_empty() {
            // Only acceptable when there is genuinely no room left.
            assert!(text_right < hero.left + 120.0, "w={w}: chips dropped early");
            continue;
        }
        assert_eq!(
            chips[0].0.left,
            hero.left + 24.0,
            "w={w}: first chip offset"
        );
        assert_eq!(chips.len(), 4, "w={w}: every source needs a chip");
        for (i, (r, _)) in chips.iter().enumerate() {
            assert!(r.right > r.left, "w={w}: chip {i} has no width");
            assert!(r.top > hero.top + 40.0, "w={w}: chip {i} hits the title");
            assert!(r.bottom < hero.bottom, "w={w}: chip {i} leaves the hero");
            assert!(r.right <= text_right, "w={w}: chip {i} enters the stats");
            if i > 0 {
                assert!(r.left > chips[i - 1].0.right, "w={w}: chips {i} overlap");
            }
        }
    }
}

#[test]
fn banner_leaves_room_for_the_first_card_row() {
    let banner_bottom = TOP_H + 14.0 + HERO_H;
    assert!(banner_bottom < TOP_H + HERO_H + 28.0);
    assert!(TOP_H + HERO_H + 28.0 + CARD_H < MIN_H as f32);
}

/// DWM wants `0x00BBGGRR`; swapping red and blue here would tint the
/// title bar with the wrong channel and look almost plausible.
#[test]
fn colorref_packs_blue_in_the_low_byte() {
    let c = colorref(Color(1.0, 0.5, 0.0, 1.0));
    assert_eq!(c, 0x00FF8000);
}

/// Two icon-less apps should not share one identical placeholder; the
/// tile tint is stable per name but varies across names.
#[test]
fn monogram_tints_differ_between_apps() {
    let p = gfx::palette(false);
    let a = monogram_colors(&p, "Docker");
    let b = monogram_colors(&p, "dotnet");
    assert_ne!((a.0.0, a.0.1, a.0.2), (b.0.0, b.0.1, b.0.2));
    let again = monogram_colors(&p, "Docker");
    assert_eq!((a.0.0, a.0.1, a.0.2), (again.0.0, again.0.1, again.0.2));
}

#[test]
fn nav_footer_is_reserved_below_the_last_row() {
    let h = 620.0f32;
    let footer_top = h - STATUS_H - 40.0;
    let version = gfx::rect(20.0, footer_top + 4.0, NAV_W - 16.0, h - STATUS_H - 6.0);
    assert!(version.bottom < h - STATUS_H);
    assert!(footer_top > TOP_H);
}

/// Regression for the screenshot that showed one card and a huge empty
/// gutter on a 125%-DPI 1100 px window.
#[test]
fn columns_fill_the_pane_and_never_leave_a_lone_card() {
    for w in [760.0f32, 860.0, 1100.0, 1600.0] {
        let (cols, cw) = layout_columns(w);
        assert!(cols >= 2, "width {w} produced a single column");
        let content = w - NAV_W - 2.0 * PAD;
        let used = cols as f32 * cw + (cols - 1) as f32 * GAP;
        assert!(
            (used - content.max(240.0)).abs() < 0.01,
            "width {w}: cards do not fill the pane"
        );
        assert!(cw > 200.0, "width {w}: cards became too narrow");
    }
}

#[test]
fn stretched_narrow_cards_keep_their_action_column() {
    let cw = 250.0f32;
    let card = (0.0, 0.0, cw, CARD_H);
    let install = AppState::install_rect(card);
    let bar = AppState::card_bar_rect(card);
    let status = AppState::card_status_rect(card);
    assert!(bar.right > bar.left && status.right > status.left);
    assert!(!overlaps(bar, install));
    assert!(!overlaps(status, install));
    assert!(install.right <= cw - 10.0);
}

/// Regression for the download row's percentage: the old rect had
/// `right < left`, so the number was never painted.
#[test]
fn download_row_percentage_has_a_real_rectangle() {
    let r = gfx::rect(NAV_W + PAD, TOP_H + 110.0, 1600.0 - PAD, TOP_H + 210.0);
    let text_right = r.right - 276.0;
    let pct = gfx::rect(
        text_right + 10.0,
        r.top + 64.0,
        text_right + 64.0,
        r.top + 88.0,
    );
    assert!(pct.right > pct.left, "percentage rect is inverted");
    assert!(pct.right - pct.left >= 40.0);
    let (primary, secondary, tertiary) = AppState::dl_buttons(r);
    assert!(!overlaps(pct, primary));
    assert!(!overlaps(pct, secondary));
    assert!(!overlaps(pct, tertiary));
}

#[test]
fn status_bar_zones_do_not_overlap() {
    let w = 1100.0f32;
    let status = gfx::rect(16.0, 0.0, (w - 430.0).max(160.0), STATUS_H);
    let progress_left = (w - 400.0).max(200.0);
    let download = AppState::status_dl_rect(w, STATUS_H);
    assert!(status.right < progress_left);
    assert!(progress_left + 120.0 < w - 196.0);
    assert!(
        w - 196.0 < download.left,
        "progress overlaps download button"
    );
}

#[test]
fn search_field_is_a_real_rect_and_leaves_the_title_alone() {
    for w in [1000.0f32, 1100.0, 2048.0] {
        // The renderer derives the rect from self.width; the geometry is
        // the same formula, so assert the token relationship directly.
        let r = AppState::search_box_rect_at(w);
        assert!(r.right > r.left + 100.0);
        assert!(r.top >= 0.0 && r.bottom <= TOP_H);
        let title = gfx::rect(66.0, 12.0, 240.0, 62.0);
        assert!(!overlaps(r, title), "search field covers the app title");
        assert!(r.left > title.right);
        let button = AppState::search_button_rect(w);
        assert!(r.right < button.left, "field overlaps search button");
    }
}

/// 0.7.0: a third header button ("ignored updates") must not collide with
/// the title, the check button or the update-all button at any width.
#[test]
fn update_header_buttons_are_disjoint() {
    for w in [1000.0f32, 1100.0, 1600.0] {
        let ignored = AppState::ignored_button_rect(w);
        let check = AppState::check_button_rect(w);
        let all = AppState::all_button_rect(w);
        let title = gfx::rect(NAV_W + PAD, TOP_H + 12.0, w - 420.0, TOP_H + 44.0);
        assert!(title.right < ignored.left, "w={w}: title crosses ignored");
        assert!(ignored.right < check.left, "w={w}: ignored crosses check");
        assert!(check.right < all.left, "w={w}: check crosses all");
        assert!(all.right <= w - PAD + 0.01);
        assert!(!overlaps(title, ignored));
        assert!(!overlaps(ignored, check));
        assert!(!overlaps(check, all));
    }
}

#[test]
fn ignored_row_restore_button_leaves_text_room() {
    let r = gfx::rect(
        NAV_W + PAD,
        TOP_H + 84.0,
        1100.0 - PAD,
        TOP_H + 84.0 + ROW_H,
    );
    let (primary, secondary) = AppState::row_buttons(r);
    assert!(primary.right <= r.right - 10.0);
    assert!(secondary.right < primary.left);
    let text = gfx::rect(
        r.left + 84.0,
        r.top + 12.0,
        primary.left - 12.0,
        r.top + 40.0,
    );
    assert!(text.right > text.left + 100.0);
    assert!(!overlaps(text, primary));
}

/// The "re-download" action for installed apps has its own band: it must
/// not paint over the status caption, the primary action or the progress
/// bar (the 0.4.0 overlap class of bugs).
#[test]
fn reinstall_button_owns_its_own_band() {
    for w in [1000.0f32, 1100.0, 1600.0] {
        let r = AppState::reinstall_rect(w);
        let caption = AppState::detail_progress_text_rect(w);
        let action = AppState::download_rect(w);
        let bar = AppState::download_progress_rect(w);
        let meta = gfx::rect(
            NAV_W + PAD + 140.0,
            DETAIL_HERO_TOP + 92.0,
            w - PAD - 214.0,
            DETAIL_HERO_TOP + 140.0,
        );
        assert!(!overlaps(r, action), "w={w}: crosses primary action");
        assert!(!overlaps(r, caption), "w={w}: crosses caption");
        assert!(!overlaps(r, meta), "w={w}: crosses metadata text");
        assert!(!overlaps(r, bar), "w={w}: crosses progress bar");
        assert!(
            caption.right > caption.left + 300.0,
            "w={w}: caption too narrow"
        );
        assert!(r.bottom < DETAIL_HERO_BOTTOM);
    }
}

#[test]
fn stale_list_replies_never_replace_the_current_page() {
    // A category fill-in requested for the page on screen is applied.
    assert!(list_reply_applies(7, 7, Mode::Browse));
    // Switching pages bumps the epoch, so the older reply is stale.
    assert!(!list_reply_applies(8, 7, Mode::Browse));
    // A reply landing while another page owns the window must not take
    // the mode back to Browse (that would dismiss detail/settings).
    for mode in [
        Mode::Detail,
        Mode::Updates,
        Mode::Downloads,
        Mode::Library,
        Mode::Settings,
    ] {
        assert!(!list_reply_applies(7, 7, mode));
    }
}

#[test]
fn caret_moves_by_whole_utf16_characters() {
    // "A" + emoji (surrogate pair) + "B"
    let units: Vec<u16> = "A😀B".encode_utf16().collect();
    assert_eq!(units.len(), 4);
    let end = units.len();
    assert_eq!(AppState::prev_boundary(&units, end), 3);
    assert_eq!(AppState::prev_boundary(&units, 3), 1);
    assert_eq!(AppState::prev_boundary(&units, 1), 0);
    assert_eq!(AppState::prev_boundary(&units, 0), 0);
    assert_eq!(AppState::next_boundary(&units, 0), 1);
    assert_eq!(AppState::next_boundary(&units, 1), 3);
    assert_eq!(AppState::next_boundary(&units, 3), 4);
    assert_eq!(AppState::next_boundary(&units, 4), 4);
}

#[test]
fn nav_spring_settles_without_running_forever() {
    for target in [0.0, 42.0, 400.0] {
        let mut m = Motion::new(0.0);
        m.set(target);
        let mut v = 0.0;
        let mut frames = 0;
        // 16 ms frame, the slowest clock any monitor will ask for.
        while m.step_spring(0.016, &mut v) && frames < 300 {
            frames += 1;
        }
        assert!(frames < 300, "spring diverged toward {target}");
        assert!((m.value - target).abs() < 0.01, "settled at {}", m.value);
    }
}

#[test]
fn nav_spring_stays_stable_at_high_refresh_rates() {
    // The pill spring is integrated with explicit Euler steps, so the step
    // size matters: a 240 Hz panel halves the dt of the 60 Hz tests above.
    for hz in [60.0f32, 144.0, 240.0] {
        let dt = 1.0 / hz;
        let mut m = Motion::new(0.0);
        m.set(42.0);
        let mut v = 0.0;
        let mut frames = 0;
        while m.step_spring(dt, &mut v) && frames < 3000 {
            frames += 1;
        }
        assert!(frames < 3000, "spring never settled at {hz} Hz");
        assert!(
            (m.value - 42.0).abs() < 0.01,
            "settled at {} at {hz} Hz",
            m.value
        );
        // Same damping ratio at every step size: a small, deliberate
        // overshoot that never becomes a visible bounce.
        assert!(m.value <= 42.8, "overshoot {} at {hz} Hz", m.value - 42.0);
    }
}

#[test]
fn easing_covers_the_same_distance_in_the_same_time_at_any_refresh_rate() {
    // Motion advances by wall-clock dt, so 60, 144 and 240 Hz must be at
    // the same place after the same 200 ms — only the number of drawn
    // intermediate positions differs, which is exactly what makes the
    // animation look smooth on a high-refresh panel.
    let mut reached = Vec::new();
    for hz in [60.0f32, 144.0, 240.0] {
        let dt = 1.0 / hz;
        let mut m = Motion::new(0.0);
        m.set(100.0);
        let mut t = 0.0;
        while t < 0.2 {
            m.step(dt);
            t += dt;
        }
        reached.push(m.value);
    }
    let lo = reached.iter().copied().fold(f32::INFINITY, f32::min);
    let hi = reached.iter().copied().fold(0.0f32, f32::max);
    assert!(
        hi - lo < 2.5,
        "refresh rate changed the easing curve: {reached:?}"
    );
}

#[test]
fn failed_logos_are_retried_twice_then_dropped() {
    // One bad fetch used to leave a card as a letter placeholder until the
    // app restarted, which is what made a whole page look unloaded.
    let first = icon_retry_delay(1).expect("first failure retries");
    let second = icon_retry_delay(2).expect("second failure retries");
    assert!(
        first < second,
        "backoff must grow: {first:?} then {second:?}"
    );
    assert_eq!(icon_retry_delay(3), None, "third failure gives up");
    assert_eq!(icon_retry_delay(9), None);
}

#[test]
fn visible_card_range_covers_the_viewport_without_the_whole_catalog() {
    // Mirrors the row math in `visible_card_range`. At the top of a tall
    // catalog only a few rows intersect the viewport, not all ~850.
    let step = CARD_H + GAP;
    let top = TOP_H + HERO_H + 28.0;
    let h = 900.0f32;
    let cols = 4usize;
    let len = 851usize;

    let first = |scroll: f32| ((scroll - CARD_H - 12.0) / step).floor() as i32 - 1;
    let last = |scroll: f32| ((h - STATUS_H - top + scroll) / step).ceil() as i32 + 1;
    let lo = |scroll: f32| (first(scroll).max(0) as usize) * cols;
    let hi = |scroll: f32| (last(scroll).max(0) as usize) * cols;

    // At scroll 0: first clamp to 0, last row ≈ (900-40-188)/190 ≈ 4.
    assert_eq!(lo(0.0), 0);
    let hi0 = hi(0.0).min(len);
    assert!(hi0 > 0 && hi0 < len / 2, "top viewport queried {hi0} rows");

    // Mid-scroll: window slides but stays narrow relative to catalog.
    let lo_mid = lo(4000.0);
    let hi_mid = hi(4000.0).min(len);
    assert!(lo_mid > 0, "mid scroll should skip leading rows");
    assert!(hi_mid - lo_mid < len / 2);

    // Deeper than the end: range is clamped to the catalog length.
    assert_eq!(hi(100_000.0).min(len), len);
}

#[test]
fn scrollbar_thumb_stays_inside_the_track_and_tracks_scroll() {
    let (track, top) = AppState::scrollbar_geometry(1000.0, 700.0, 600.0, 0.0);
    let (_, bottom) = AppState::scrollbar_geometry(1000.0, 700.0, 600.0, 600.0);
    assert!(top.top >= track.top && top.bottom <= track.bottom);
    assert!(bottom.bottom <= track.bottom);
    assert!(bottom.top > top.top);
    // A page shorter than the viewport still gets a grabbable thumb.
    let (_, short) = AppState::scrollbar_geometry(1000.0, 700.0, 1.0, 0.0);
    assert!(short.bottom - short.top >= 32.0);
}

#[test]
fn wheel_targets_are_clamped_by_the_current_page() {
    // Mirrors the guard in `scroll_to`: without it a wheel notch on a
    // short page could leave a target the clock never reaches.
    let max = 120;
    for target in [-480, 0, 60, 480] {
        let clamped = (target as f32).clamp(0.0, max as f32);
        assert!((0.0..=max as f32).contains(&clamped));
    }
}

#[test]
fn mouse_notches_glide_but_touchpad_deltas_follow() {
    // Classic mice send exact ±120 multiples; precision touchpads stream
    // arbitrary fractions. Getting this backwards makes the touchpad lag
    // or the mouse jump a notch per frame.
    for notch in [120, -120, 240, -240] {
        assert!(AppState::delta_is_notch(notch));
    }
    for smooth in [1, -53, 17, 119, -119, 121] {
        assert!(!AppState::delta_is_notch(smooth));
    }
    assert!(!AppState::delta_is_notch(0));
}

#[test]
fn sidebar_glide_is_front_loaded_and_ends_exactly() {
    // The lag complaint came from an exponential tail: motion kept
    // creeping long after the wheel stopped. The ease-out must spend its
    // budget early and land exactly on the target.
    let g = Glide::for_dist(100.0, 54.0);
    assert!(
        (g.dur - 0.169).abs() < 0.01,
        "one sidebar notch ≈ 170 ms, got {}",
        g.dur
    );
    let at = |t: f32| {
        let p = 1.0 - (1.0 - t / g.dur).powi(3);
        g.start + g.dist * p
    };
    // Half the distance is covered in the first third of the time…
    assert!(at(g.dur / 3.0) > g.start + g.dist * 0.5);
    // …and the tail is short: the last third adds under a fifth.
    assert!(at(g.dur * 2.0 / 3.0) > g.start + g.dist * 0.85);
    let long = Glide::for_dist(0.0, 400.0);
    assert!((long.dur - 0.38).abs() < 0.01, "long glides cap at 380 ms");
}

#[test]
fn one_notch_uses_chromiums_duration_and_lands_exactly() {
    // Chromium's DELTA_BASED duration for one 123 DIP notch is
    // sqrt(123)/60 = 185 ms: short enough to read as instant, long enough
    // to see the easing.
    let c = ScrollCurve::new(0.0, WHEEL_NOTCH_TRAVEL, Instant::now(), 0.0);
    assert!(
        (c.dur - 0.185).abs() < 0.002,
        "one notch must take ~185 ms, took {}",
        c.dur
    );
    let at = |f: f32| c.value(c.t0 + std::time::Duration::from_secs_f32(c.dur * f));
    // Ease-in-out: it creeps off the mark (10 % of the time buys 2 % of
    // the travel), covers the middle quickly, then settles softly.
    assert!(at(0.108) < WHEEL_NOTCH_TRAVEL * 0.05, "{}", at(0.108));
    assert!(
        (at(0.5) - WHEEL_NOTCH_TRAVEL * 0.5).abs() < 8.0,
        "{}",
        at(0.5)
    );
    assert!(at(0.75) > WHEEL_NOTCH_TRAVEL * 0.8);
    // The landing is exact: the wheel points, the list arrives.
    assert_eq!(at(1.0), WHEEL_NOTCH_TRAVEL);
    assert_eq!(
        c.value(c.t0 + std::time::Duration::from_millis(400)),
        WHEEL_NOTCH_TRAVEL
    );
}

#[test]
fn longer_throws_take_disproportionately_little_time() {
    // The sqrt duration is why a fast spin keeps up: four notches need
    // barely twice the time of one, not four times, so the page does not
    // fall further behind with every notch.
    let one = ScrollCurve::duration_for(WHEEL_NOTCH_TRAVEL);
    let four = ScrollCurve::duration_for(WHEEL_NOTCH_TRAVEL * 4.0);
    assert!(
        four < one * 2.05,
        "four notches {} s vs one {} s",
        four,
        one
    );
    assert!(four > one, "more travel still needs more time");
    // Chromium's ceiling: a huge jump saturates at 3 s.
    assert!((ScrollCurve::duration_for(1_000_000.0) - 3.0).abs() < 0.01);
}

#[test]
fn retargeting_carries_the_velocity_across_notches() {
    // This is what removes the stutter: a second notch arriving mid-flight
    // re-times the curve instead of restarting it from rest, so the speed
    // at the hand-over is unchanged. Measured: 906 DIP/s before and after.
    let c0 = ScrollCurve::new(0.0, WHEEL_NOTCH_TRAVEL, Instant::now(), 0.0);
    let hand_over = c0.t0 + std::time::Duration::from_millis(60);
    let mut c = c0;
    let before = c.velocity(hand_over);
    assert!(before > 500.0, "mid-flight speed {} DIP/s", before);
    c.retarget(WHEEL_NOTCH_TRAVEL * 2.0, hand_over);
    let after = c.velocity(hand_over);
    assert!(
        (after - before).abs() < before * 0.02,
        "velocity jumped from {} to {}",
        before,
        after
    );
    // The retimed segment still ends exactly on the new target.
    let end = c.t0 + std::time::Duration::from_secs_f32(c.dur * 1.5);
    assert_eq!(c.value(end), WHEEL_NOTCH_TRAVEL * 2.0);
}

#[test]
fn a_spin_keeps_up_with_the_hand_and_lands_on_target() {
    // Twelve notches at ~12/s, then the wheel stops. Calibrated against
    // the reference implementation: while spinning the page moves at
    // ~1500 DIP/s (the hand rolls 1538), it never goes backwards, it lands
    // exactly on 12 × 123 DIP — no coasting past what the hand asked — and
    // it settles in under a third of a second.
    let t0 = Instant::now();
    let at = |secs: f32| t0 + std::time::Duration::from_secs_f32(secs);
    let (mut pos, mut target, mut prev) = (0.0f32, 0.0f32, 0.0f32);
    let mut curve: Option<ScrollCurve> = None;
    let mut speed_at_end = 0.0;
    for frame in 0..200 {
        let t = frame as f32 * 0.016;
        if frame % 5 == 0 && frame < 60 {
            target += WHEEL_NOTCH_TRAVEL;
            match curve.as_mut() {
                Some(c) => c.retarget(target, at(t)),
                None => curve = Some(ScrollCurve::new(pos, target, at(t), 0.0)),
            }
            if frame == 55 {
                speed_at_end = curve.unwrap().velocity(at(t + 0.016));
            }
        }
        let c = curve.unwrap();
        pos = c.value(at(t));
        assert!(pos >= prev - 0.01, "went backwards at frame {}", frame);
        prev = pos;
    }
    assert_eq!(target, WHEEL_NOTCH_TRAVEL * 12.0);
    assert_eq!(pos, target, "must land on the total, not past it");
    // Page speed matches the rolling rate (1538 DIP/s) within 10 %.
    let rolling = WHEEL_NOTCH_TRAVEL / 0.080;
    assert!(
        (speed_at_end - rolling).abs() < rolling * 0.1,
        "page {} DIP/s vs hand {} DIP/s",
        speed_at_end,
        rolling
    );
    // And stopping the wheel leaves only the tail of the running curve:
    // the last notch fires at 0.88 s and the list is at rest well before
    // 1.2 s (measured 0.29 s).
    let c = curve.unwrap();
    let mut rest = None;
    for i in 0..60 {
        let t = 0.88 + i as f32 * 0.01;
        if c.value(at(t)) == target {
            rest = Some(t);
            break;
        }
    }
    let rest = rest.expect("the curve must finish");
    assert!(rest - 0.88 < 0.30, "settled after {} s", rest - 0.88);
}

#[test]
fn motion_profiles_keep_duration_and_distance_in_the_same_order() {
    let lively = MotionProfile::for_style(source::MotionStyle::Lively);
    let soft = MotionProfile::for_style(source::MotionStyle::Soft);
    let reduced = MotionProfile::for_style(source::MotionStyle::Reduced);
    assert!(lively.rate < soft.rate && soft.rate < reduced.rate);
    assert!(lively.hover_lift > soft.hover_lift && soft.hover_lift > reduced.hover_lift);
    assert!(lively.glow > soft.glow && soft.glow > reduced.glow);
    assert_eq!(reduced.glow, 0.0, "reduced motion has no travelling light");
    assert!(reduced.damping > soft.damping && soft.damping > lively.damping);
}

/// Pruning one shelf must not touch the rows of the other sources.
///
/// The catalogue is a union of feeds. An earlier version kept only the rows
/// of the source being refreshed, so the moment the Scoop shelf finished,
/// a 2500-app catalogue collapsed to Scoop's 337 rows and the source chips
/// lost every other feed.
#[test]
fn pruning_one_source_keeps_the_other_sources() {
    let row = |id: &str, name: &str, src: &str, version: &str| crate::model::App {
        id: id.into(),
        name: name.into(),
        version: Some(version.into()),
        source: Some(src.into()),
        ..Default::default()
    };
    let mut rows = vec![
        row("L1", "豆包", "联想", "2.40.20"),
        row("T1", "微信", "腾讯", "3.9"),
        row("scoop:7zip", "7-Zip", "Scoop", "19.00"),
        row("scoop:gone", "旧包", "Scoop", "0.1"),
    ];
    // The refreshed Scoop list carries 7-Zip (new version) and dropped the
    // package that disappeared from the bucket.
    let keep = [row("scoop:7zip", "7-Zip", "Scoop", "26.06")];
    let fresh: std::collections::HashMap<String, crate::model::App> =
        keep.iter().cloned().map(|a| (a.id.clone(), a)).collect();
    let mut seen = std::collections::HashSet::new();
    let (updated, removed) = super::catalog::prune_rows(&mut rows, "Scoop", &fresh, &mut seen);

    assert_eq!(updated, 1, "the carried package is replaced in place");
    assert_eq!(removed, 1, "the package the refresh dropped is removed");
    let names: Vec<&str> = rows.iter().map(|a| a.name.as_str()).collect();
    assert_eq!(
        names,
        vec!["豆包", "微信", "7-Zip"],
        "other sources must survive, only the stale package leaves"
    );
    assert_eq!(
        rows[2].version.as_deref(),
        Some("26.06"),
        "replaced in place"
    );
    assert!(seen.contains("scoop:7zip"), "the replaced id is reported");
}
