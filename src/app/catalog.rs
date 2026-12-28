//! Catalog loading, source merging, shelves and icon queues.

use super::*;

/// Replace the rows one source contributed with a re-verified list.
///
/// The catalogue is a union of shelves, so pruning one of them must leave the
/// others untouched: keeping only the rows of `source` once turned a 2500-app
/// catalogue into the 337 rows of a single source the moment one shelf
/// finished refreshing.
///
/// Rows of `source` that the new list still carries are replaced in place;
/// rows it dropped are removed. Rows of every other source stay. Returns the
/// number of replaced rows and the number of removed ones.
pub(super) fn prune_rows(
    rows: &mut Vec<App>,
    source: &str,
    fresh: &HashMap<String, App>,
    seen: &mut HashSet<String>,
) -> (usize, usize) {
    let before = rows.len();
    let mut updated = 0usize;
    rows.retain_mut(|a| {
        if a.origin() != source {
            return true;
        }
        match fresh.get(&a.id) {
            Some(newer) => {
                seen.insert(a.id.clone());
                updated += 1;
                *a = newer.clone();
                true
            }
            // The refreshed list no longer carries this package, so it leaves
            // the page instead of lingering as a stale card.
            None => false,
        }
    });
    (updated, before - rows.len())
}

impl AppState {
    /// Logos are fetched for what is on screen, and nothing else.
    ///
    /// Walking `apps` from index 0 was fine while a page held a few dozen
    /// rows; with 851 rows it meant that after scrolling down a page the queue
    /// was still working through rows the user had already passed, so the
    /// cards on screen kept their letter placeholders. Appending the whole
    /// list after the visible window fixed that but caused a worse problem:
    /// every refill re-fetched rows that had just been evicted, the 400-entry
    /// bitmap cache thrashed, and icons already on screen were thrown away
    /// again. The viewport (plus the margin row `visible_card_range` adds) is
    /// the only thing worth holding, and it is small enough that a refill
    /// finishes in a couple of hundred milliseconds.
    pub(super) fn icon_want_list(&self) -> Vec<String> {
        let (lo, hi) = self.visible_card_range(self.apps.len());
        let hi = hi.min(self.apps.len());
        let mut urls: Vec<String> = Vec::with_capacity(hi.saturating_sub(lo) + 16);
        for a in &self.apps[lo.min(hi)..hi] {
            if let Some(u) = a.logo_url() {
                urls.push(u.to_string());
            }
        }
        // The update list is small and always visible from its own page.
        urls.extend(self.updates.iter().filter_map(|u| u.logo.clone()));
        urls
    }

    /// Is this logo worth asking for right now?
    pub(super) fn icon_needed(&self, url: &str) -> bool {
        if self.gfx.icons.contains_key(url)
            || self.icon_failed.contains(url)
            || self.pending_icons.contains(url)
        {
            return false;
        }
        match self.icon_retry.get(url) {
            Some((_, at)) => Instant::now() >= *at,
            None => true,
        }
    }

    /// Fetch logos through a small fixed worker pool. Spawning one thread per
    /// URL (28 at a time) saturated WinHTTP and made the first paint sluggish.
    pub fn queue_icons(&mut self) {
        let mut pending: Vec<String> = Vec::new();
        for url in self.icon_want_list() {
            if !self.icon_needed(&url) {
                continue;
            }
            self.pending_icons.insert(url.clone());
            pending.push(url);
            // One screen plus the margin row: a scrolled page fills in one
            // pass, and the call never asks for rows the user cannot see.
            if pending.len() >= 64 {
                break;
            }
        }
        if self.icon_probe {
            net::log(&format!(
                "ICONQ apps={} have={} queued={} inflight={} retry={} failed={}",
                self.apps.len(),
                self.gfx.icons.len(),
                pending.len(),
                self.pending_icons.len(),
                self.icon_retry.len(),
                self.icon_failed.len()
            ));
        }
        if pending.is_empty() {
            return;
        }
        let workers = pending.len().min(6);
        let queue = Arc::new(Mutex::new(VecDeque::from(pending)));
        let h = self.hwnd_usize();
        let cap = self.gfx.icon_cap_px();
        for _ in 0..workers {
            let q = Arc::clone(&queue);
            std::thread::spawn(move || {
                let mut batch: Vec<(String, Option<gfx::DecodedIcon>)> = Vec::new();
                loop {
                    let next = q.lock().ok().and_then(|mut g| g.pop_front());
                    let Some(url) = next else { break };
                    // Disk first: a remembered answer costs zero network. Only
                    // true misses fetch, and a failed fetch is not cached, so
                    // the next launch retries it.
                    let bytes = match iconcache::read(&url) {
                        Some(bytes) => bytes,
                        None => {
                            let bytes = net::fetch_binary(&url).unwrap_or_default();
                            iconcache::write(&url, &bytes);
                            bytes
                        }
                    };
                    // Decode off the UI thread: ~850 WIC decodes serialized
                    // through the message pump made every cold start look
                    // like a fresh download even when everything was cached.
                    // Failures post as None and keep the placeholder.
                    batch.push((url, gfx::decode_pixels(&bytes, cap)));
                    if batch.len() >= 24 {
                        post(
                            h,
                            WM_APP_ICON,
                            Payload::IconBatch(std::mem::take(&mut batch)),
                        );
                    }
                }
                if !batch.is_empty() {
                    post(h, WM_APP_ICON, Payload::IconBatch(batch));
                }
            });
        }
    }

    /// Pull logos for whatever the viewport shows right now.
    ///
    /// Runs on the frame clock: the throttle plus a cheap "anything missing?"
    /// check over ~20 visible cards makes an already-complete screen free,
    /// while a scrolled page starts fetching on the first frame instead of
    /// waiting for the next wheel notch.
    pub(super) fn queue_visible_icons(&mut self) {
        if self.last_icon_queue.elapsed() < Duration::from_millis(120) {
            return;
        }
        let (lo, hi) = self.visible_card_range(self.apps.len());
        let hi = hi.min(self.apps.len());
        let mut missing = false;
        for a in &self.apps[lo.min(hi)..hi] {
            if a.logo_url().is_some_and(|url| self.icon_needed(url)) {
                missing = true;
                break;
            }
        }
        if missing {
            self.last_icon_queue = Instant::now();
            self.queue_icons();
        }
    }

    /// Rebuild the chip row (names + counts) from the catalog. Called whenever
    /// the catalog changes shape, including after dead links are removed.
    pub(super) fn recompute_sources(&mut self) {
        let mut sources: Vec<String> = Vec::new();
        for a in &self.catalog_all {
            if !sources.iter().any(|s| s == a.origin()) {
                sources.push(a.origin().to_string());
            }
        }
        self.source_counts = sources
            .iter()
            .map(|s| self.catalog_all.iter().filter(|a| a.origin() == s).count())
            .collect();
        self.sources = sources;
        // A Lenovo-only category cannot honour a "腾讯" filter: fall back to
        // "all sources" instead of showing an empty page.
        if self
            .source_filter
            .as_ref()
            .is_some_and(|f| !self.sources.contains(f))
        {
            self.source_filter = None;
        }
    }

    pub(super) fn set_apps(&mut self, apps: Vec<App>, title: &str) {
        self.set_apps_opts(apps, title, true);
    }

    /// `animate = false` replaces the rows of a page that is already on
    /// screen (the worker finishing a category the user is looking at), so the
    /// filled-in result arrives without replaying the entry animation.
    /// Append a freshly fetched Microsoft Store shelf to the open catalog.
    ///
    /// The shelf is fetched outside the catalog job because a full sweep is
    /// ~45 requests that each take seconds; holding the first real page for two
    /// minutes to add rows nobody has scrolled to yet is the wrong trade. Rows
    /// the catalog already carries are skipped (same product, another source)
    /// and the scroll offset survives.
    /// The aggregate snapshot is taken before the three background shelves
    /// finish. If another reload races them, do not erase rows already painted
    /// just because that particular snapshot did not include them yet.
    pub(super) fn preserve_async_shelves(&self, mut apps: Vec<App>) -> Vec<App> {
        let disabled = &self.settings.disabled;
        let shelves = [crate::store::NAME, crate::choco::NAME, crate::scoop::NAME];
        for name in shelves {
            if disabled.iter().any(|d| d == name) {
                continue;
            }
            let have: HashSet<String> = apps
                .iter()
                .filter(|a| a.origin() == name)
                .map(|a| a.id.clone())
                .collect();
            let names: HashSet<String> = apps.iter().map(|a| source::normalise(&a.name)).collect();
            for a in self.home.iter().filter(|a| a.origin() == name) {
                if !have.contains(&a.id) && !names.contains(&source::normalise(&a.name)) {
                    apps.push(a.clone());
                }
            }
        }
        apps
    }

    pub(crate) fn merge_shelf(&mut self, source: &str, rows: Vec<App>) {
        // A background refresh can finish after the user turns the source off.
        // Do not let it quietly repopulate the shelf.
        if crate::source::load_settings()
            .disabled
            .iter()
            .any(|d| d == source)
        {
            return;
        }
        if rows.is_empty() {
            return;
        }
        let mut have: HashSet<String> = self
            .update_catalog
            .iter()
            .map(|a| source::normalise(&a.name))
            .collect();
        let mut fresh: Vec<App> = Vec::new();
        for a in rows {
            if have.insert(source::normalise(&a.name)) {
                fresh.push(a);
            }
        }
        let added = fresh.len();
        if added == 0 {
            return;
        }
        net::log(&format!("SHELF merged={} total={}", added, self.home.len()));
        // `update_catalog` feeds the update matcher, `home` feeds the pages.
        self.update_catalog.extend(fresh.iter().cloned());
        self.home.extend(fresh);
        // A search result is a snapshot of the query: growing it underneath the
        // user would look like the search changed its mind.
        if self.mode != Mode::Browse || !self.search.is_empty() {
            self.invalidate();
            return;
        }
        let title = self.list_title.clone();
        let rows: Vec<App> = if self.active_nav == 0 {
            self.home.clone()
        } else {
            let cats = self
                .nav
                .get(self.active_nav)
                .map(|n| n.cats.clone())
                .unwrap_or_default();
            self.home
                .iter()
                .filter(|a| {
                    a.category
                        .as_deref()
                        .is_some_and(|c| cats.iter().any(|k| k == c))
                })
                .cloned()
                .collect()
        };
        self.set_apps_opts(rows, &title, false);
        // "新增 326 款（Scoop）" reads the same whether the source name is
        // Chinese or ASCII; the old "款{}应用" ran the two together.
        self.status = format!(
            "{}  ·  新增 {} 款（{}）  ·  共 {} 款",
            title,
            added,
            source,
            self.apps.len()
        );
    }

    /// Replace everything one source contributed with a re-verified list.
    ///
    /// The Chocolatey pass proves which packages actually install something.
    /// Rows it rejected have to leave the page that is already on screen, not
    /// just the next launch: a card that fails on click is worse than a card
    /// that was never shown.
    pub(crate) fn prune_source_shelf(&mut self, source: &str, keep: &[App]) {
        if crate::source::load_settings()
            .disabled
            .iter()
            .any(|d| d == source)
        {
            return;
        }
        // A refresh is a replacement, not just a deletion pass. Replacing
        // same-id rows in place matters for Chocolatey: the feed author is the
        // publisher claim used when a vendor's "latest" digest has drifted.
        let fresh: HashMap<String, App> = keep.iter().cloned().map(|a| (a.id.clone(), a)).collect();
        let before = self.home.len();
        let mut seen = HashSet::new();
        let (updated, _) = prune_rows(&mut self.home, source, &fresh, &mut seen);
        {
            // The update catalogue follows the same rule, but it must not
            // claim the ids it just handled: those still count as "missing"
            // for the page below.
            let mut cat_seen = HashSet::new();
            prune_rows(&mut self.update_catalog, source, &fresh, &mut cat_seen);
        }
        // Rows absent from the old shelf are new; do not append them twice to
        // the update catalogue if the caller already merged them.
        let home_names: HashSet<String> = self
            .home
            .iter()
            .map(|a| source::normalise(&a.name))
            .collect();
        let missing: Vec<App> = keep
            .iter()
            .filter(|a| {
                !seen.contains(&a.id)
                    && !self.home.iter().any(|old| {
                        old.origin() != source
                            && source::normalise(&old.name) == source::normalise(&a.name)
                    })
            })
            .filter(|a| !home_names.contains(&source::normalise(&a.name)) || seen.contains(&a.id))
            .cloned()
            .collect();
        let added = missing.len();
        self.update_catalog.extend(missing.iter().cloned());
        self.home.extend(missing);
        let removed = before.saturating_sub(self.home.len() - added);
        net::log(&format!(
            "SHELF replaced source={} updated={} added={} removed={} total={}",
            source,
            updated,
            added,
            removed,
            self.home.len()
        ));
        if added == 0 && updated == 0 && removed == 0 {
            return;
        }
        if self.mode != Mode::Browse || !self.search.is_empty() {
            self.invalidate();
            return;
        }
        let title = self.list_title.clone();
        let rows: Vec<App> = if self.active_nav == 0 {
            self.home.clone()
        } else {
            let cats = self
                .nav
                .get(self.active_nav)
                .map(|n| n.cats.clone())
                .unwrap_or_default();
            self.home
                .iter()
                .filter(|a| {
                    a.category
                        .as_deref()
                        .is_some_and(|c| cats.iter().any(|k| k == c))
                })
                .cloned()
                .collect()
        };
        self.set_apps_opts(rows, &title, false);
        let mut parts = Vec::new();
        if updated > 0 {
            parts.push(format!("更新 {} 款", updated));
        }
        if added > 0 {
            parts.push(format!("新增 {} 款", added));
        }
        if removed > 0 {
            parts.push(format!("隐藏 {} 款", removed));
        }
        self.status = format!(
            "{}（{}）  ·  共 {} 款",
            title,
            parts.join("，"),
            self.apps.len()
        );
    }

    pub(super) fn set_apps_opts(&mut self, apps: Vec<App>, title: &str, animate: bool) {
        // A refresh of the page already on screen must not yank the reader
        // back to the top: the catalog lands a second or two after launch, and
        // by then the list may already be scrolled halfway down.
        let same_page = self.mode == Mode::Browse
            && self.list_title == title
            && !self.apps.is_empty()
            && self.search.is_empty();
        let keep_scroll = same_page && self.scroll_px() > 0.0;
        let prev_scroll = self.scroll_px();
        self.catalog_all = apps;
        self.recompute_sources();
        self.apply_source_filter();
        self.list_title = title.to_string();
        if keep_scroll {
            let max = self.max_scroll() as f32;
            self.set_scroll(prev_scroll.min(max).round() as i32);
        } else {
            self.set_scroll(0);
        }
        self.mode = Mode::Browse;
        self.loading = false;
        self.status = match &self.source_filter {
            Some(f) => format!(
                "{}  ·  仅看 {} 源  ·  共 {} 款应用",
                title,
                f,
                self.apps.len()
            ),
            None if self.sources.len() > 1 => format!(
                "{}  ·  {} 个来源  ·  共 {} 款应用",
                title,
                self.sources.len(),
                self.apps.len()
            ),
            None => format!("{}  ·  共 {} 款应用", title, self.apps.len()),
        };
        self.queue_icons();
        if animate {
            self.bump_page();
        }
        self.invalidate();
    }

    /// Rebuild the per-row labels and the installed-state lookup from `apps`.
    /// Both are pure functions of the row (plus the registry snapshot), so a
    /// paint never re-runs `html_to_text` or the installed-name match.
    pub(crate) fn refresh_card_derived(&mut self) {
        let texts: Vec<CardText> = self.apps.iter().map(CardText::new).collect();
        let local: Vec<Option<InstalledApp>> = self
            .apps
            .iter()
            .map(|a| self.inventory.status(&a.name, a.version.as_deref()))
            .collect();
        self.card_texts = texts;
        self.card_local = local;
    }

    /// Re-match the installed snapshot after a registry or Store scan.
    pub(crate) fn refresh_card_local(&mut self) {
        let local: Vec<Option<InstalledApp>> = self
            .apps
            .iter()
            .map(|a| self.inventory.status(&a.name, a.version.as_deref()))
            .collect();
        self.card_local = local;
    }

    /// Rebuild the visible list from the unfiltered one. Pure in-memory, so
    /// clicking a source chip is instant and never hits the network.
    pub(crate) fn apply_source_filter(&mut self) {
        self.apps = match &self.source_filter {
            Some(f) => self
                .catalog_all
                .iter()
                .filter(|a| a.origin() == f)
                .cloned()
                .collect(),
            None => self.catalog_all.clone(),
        };
        // Derived labels depend only on the row, so compute them once here.
        self.refresh_card_derived();
        let max = self.max_scroll();
        let v = self.scroll.min(max).max(0);
        self.set_scroll(v);
    }

    /// A source switched off in Settings disappears from the current session
    /// too. Without this the chip and its cards stayed until the next restart,
    /// even though the network fetch already respected the setting.
    pub(crate) fn drop_disabled_sources(&mut self) {
        let disabled = self.settings.disabled.clone();
        if disabled.is_empty() {
            return;
        }
        let keep = |a: &App| !disabled.iter().any(|d| d == a.origin());
        self.catalog_all.retain(keep);
        self.home.retain(keep);
        self.update_catalog.retain(keep);
        if self
            .source_filter
            .as_ref()
            .is_some_and(|f| disabled.contains(f))
        {
            self.source_filter = None;
        }
        self.recompute_sources();
        self.apply_source_filter();
        if self.search_preview {
            self.preview_search();
        }
        self.queue_icons();
        self.invalidate();
    }

    pub(crate) fn set_source_filter(&mut self, filter: Option<String>) {
        let changed = self.source_filter != filter;
        self.source_filter = filter;
        if changed {
            self.save_view();
        }
        self.apply_source_filter();
        self.set_scroll(0);
        self.status = match &self.source_filter {
            Some(f) => format!("仅显示 {} 源的应用  ·  {} 款", f, self.apps.len()),
            None => format!("显示全部软件源  ·  {} 款应用", self.apps.len()),
        };
        self.queue_icons();
        self.bump_page();
        self.invalidate();
    }

    /// Source chips live in the hero banner, replacing the decorative tagline.
    /// Fixed-width chips keep the hit-test independent of glyph metrics.
    pub(super) fn source_chip_rects(&self, w: f32) -> Vec<(D2D_RECT_F, Option<String>)> {
        source_chips(w, &self.sources, &self.source_counts)
    }

    /// Spend a fixed slice of this frame on logo uploads.
    ///
    /// `CreateBitmap` + `CopyFromMemory` cost about a millisecond per image on
    /// the render thread, so posting a whole batch as one message froze the
    /// UI for ~26 ms — one visible hitch every 400 ms during a fast spin, just
    /// when the user is moving quickly. Draining the queue a slice at a time
    /// spreads the same work across frames that were going to be drawn anyway.
    pub(super) fn pump_icon_inbox(&mut self) {
        let start = Instant::now();
        // While the grid is scrolling the frame budget belongs to motion:
        // uploads drop to a thin slice and the rest waits for the settle.
        let budget = if self.scroll_curve.is_some() {
            Duration::from_micros(450)
        } else {
            Duration::from_micros(1500)
        };
        let mut any = false;
        let mut drained = 0;
        let mut bad = 0;
        while let Some((key, px)) = self.icon_inbox.pop_front() {
            let ok = self.gfx.upload_icon(key, &px);
            any |= ok;
            if !ok {
                bad += 1;
            }
            drained += 1;
            if start.elapsed() >= budget {
                break;
            }
        }
        if drained > 0 && self.icon_probe {
            net::log(&format!(
                "ICONP drained={} left={} ok={} bad={} retry={} failed={} cost={:.2}ms",
                drained,
                self.icon_inbox.len(),
                any,
                bad,
                self.icon_retry.len(),
                self.icon_failed.len(),
                start.elapsed().as_secs_f32() * 1000.0
            ));
        }
        if any {
            self.invalidate();
        }
    }

    /// Ask the shell for the icons of the "我的软件" rows on screen.
    ///
    /// Extraction is a file read plus a resource lookup, so it runs on a worker
    /// and the pixels come back through `icon_inbox`, which uploads them a
    /// slice at a time. Only rows without a bitmap are requested, so a repaint
    /// never re-asks for the same row and an executable with no icon keeps its
    /// letter tile without costing another proposal per frame.
    pub(crate) fn queue_library_icons(&mut self) {
        if self.mode != Mode::Library
            || self.last_lib_icon_req.elapsed() < Duration::from_millis(120)
        {
            return;
        }
        let cap = self.gfx.icon_cap_px();
        let mut paths: Vec<String> = Vec::new();
        let mut rows = 0usize;
        let mut no_launch = 0usize;
        for i in 0..self.lib_rows.len() {
            if self.lib_row_rect(i).is_none() {
                continue;
            }
            rows += 1;
            let Some(p) = self.lib_rows[i].icon.as_ref() else {
                no_launch += 1;
                continue;
            };
            let path = p.to_string_lossy().to_string();
            let key = lib_icon_key(&path);
            if self.gfx.icons.contains_key(&key)
                || self.lib_icon_failed.contains(&key)
                || !self.lib_icon_wanted.insert(key)
            {
                continue;
            }
            paths.push(path);
            // One screenful: a deeper batch would keep the worker busy with
            // rows the user has already scrolled past.
            if paths.len() >= 48 {
                break;
            }
        }
        if paths.is_empty() {
            if self.icon_probe && rows > 0 {
                net::log(&format!(
                    "LIBQ rows={} no_launch={} queued=0 failed={}",
                    rows,
                    no_launch,
                    self.lib_icon_failed.len()
                ));
            }
            return;
        }
        if self.icon_probe {
            net::log(&format!(
                "LIBQ rows={} no_launch={} queued={} failed={}",
                rows,
                no_launch,
                paths.len(),
                self.lib_icon_failed.len()
            ));
        }
        self.last_lib_icon_req = Instant::now();
        let h = self.hwnd_usize();
        std::thread::spawn(move || {
            let batch: Vec<(String, Option<gfx::DecodedIcon>)> = paths
                .into_iter()
                .map(|path| {
                    let px = crate::fileicons::extract(&path, cap);
                    (lib_icon_key(&path), px)
                })
                .collect();
            post(h, WM_APP_LIB_ICON, Payload::LibIcons(batch));
        });
    }
}

/// Invalidate an in-flight aggregate when source settings change. The next
/// explicit reload starts a new epoch; old results must not restore a source
/// the user just switched off.
pub(crate) fn invalidate_catalog_load() {
    DATA_EPOCH.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
}

/// Kick off the initial network load on a worker thread.
pub fn start_load(hwnd_usize: usize) {
    let warm = CACHE_WARM.load(Ordering::Relaxed);
    let epoch = DATA_EPOCH.fetch_add(1, Ordering::SeqCst) + 1;
    std::thread::spawn(move || {
        // A young disk snapshot stands in for the full re-fetch: one light
        // token call puts category/search/detail requests to work immediately
        // without waiting on 1940 rows and a batch of link probes. Past the
        // freshness window the fetch still paints from the cached rows that
        // AppState::new already restored, with link probes off the critical path.
        let mut cached = catcache::load();
        let fresh = cached
            .as_ref()
            .is_some_and(|c| catcache::is_fresh(c, crate::update::now()));
        let token = match net::register() {
            Ok(t) => t,
            Err(e) => {
                if let Some(c) = cached.take() {
                    net::log(&format!("CATALOG register failed, keeping cache: {}", e));
                    post(
                        hwnd_usize,
                        WM_APP_DATA,
                        Payload::Data(Ok((String::new(), c.classes, c.apps)), epoch),
                    );
                } else {
                    post(hwnd_usize, WM_APP_DATA, Payload::Data(Err(e), epoch));
                }
                String::new()
            }
        };
        if !token.is_empty() {
            if fresh {
                if let Some(c) = cached {
                    net::log(&format!(
                        "CATALOG fresh reuse apps={} saved_at={}",
                        c.apps.len(),
                        c.saved_at
                    ));
                    post(
                        hwnd_usize,
                        WM_APP_DATA,
                        Payload::Data(Ok((token, c.classes, c.apps)), epoch),
                    );
                }
            } else {
                type Loaded = (String, Vec<ClassGroup>, Vec<App>, Vec<App>);
                let result = (|| -> Result<Loaded, String> {
                    let classes = net::classes(&token)?;
                    // One merged list from every enabled source; the sidebar
                    // still navigates Lenovo categories, the landing page shows
                    // everything. Link probing is deliberately left out so the
                    // catalog can paint before any HEAD probe finishes.
                    let mut progress = |d: usize, t: usize| {
                        if warm {
                            // Cached rows are already interactive; a status
                            // update from the background would only flash over
                            // whatever category the user just opened.
                            crate::net::log(&format!("后台刷新软件源 {}/{}", d, t));
                        } else {
                            post(
                                hwnd_usize,
                                WM_APP_STATUS,
                                Payload::Status(format!("正在加载应用目录软件源 {}/{}…", d, t)),
                            );
                        }
                    };
                    let mut note = |text: &str| {
                        if warm {
                            crate::net::log(&format!("CATALOG note {}", text));
                        } else {
                            post(hwnd_usize, WM_APP_STATUS, Payload::Status(text.to_string()));
                        }
                    };
                    let merged =
                        crate::source::catalog_unrepaired(&token, &mut progress, &mut note);
                    if merged.apps.is_empty() {
                        return Err(if merged.warnings.is_empty() {
                            "无法获取应用目录".to_string()
                        } else {
                            merged.warnings.join("；")
                        });
                    }
                    // Persist before posting: the next cold start paints this
                    // snapshot instead of a spinner. Worker-thread I/O keeps
                    // the UI thread free.
                    catcache::save(&classes, &merged.apps);
                    Ok((token, classes, merged.apps.clone(), merged.apps))
                })();
                // Post the catalog first, then queue link repair behind it:
                // the scheduler may not start probing before the first paint
                // has received the rows it is meant to correct.
                let repair = match &result {
                    Ok((token, classes, _, apps)) => {
                        Some((token.clone(), classes.clone(), apps.clone()))
                    }
                    Err(_) => None,
                };
                post(
                    hwnd_usize,
                    WM_APP_DATA,
                    Payload::Data(result.map(|(t, c, a, _)| (t, c, a)), epoch),
                );
                if let Some((repair_token, repair_classes, mut repair_apps)) = repair {
                    crate::scheduler::submit(crate::scheduler::priority::REPAIR, move || {
                        let mut quiet = |_: &str| {};
                        let _ = crate::source::repair_links(
                            &repair_token,
                            &mut repair_apps,
                            &mut quiet,
                        );
                        catcache::save(&repair_classes, &repair_apps);
                        post(
                            hwnd_usize,
                            WM_APP_REPAIR,
                            Payload::Repair(repair_apps, epoch),
                        );
                    });
                }
            }
        }
        // The Store shelf runs on its own clock: ~45 requests that each take
        // seconds, so it never sits in front of the catalog that just painted.
        // It writes its own cache and hands the rows over when they arrive.
        let store_on = !crate::source::load_settings()
            .disabled
            .iter()
            .any(|d| d == crate::store::NAME);
        if store_on && !crate::store::is_fresh() {
            // Background shelves report progress to the log only: painting
            // "正在补充… x/y" over the status bar made a responsive storefront
            // look stuck while the user was already browsing cached rows.
            let h = hwnd_usize;
            crate::scheduler::submit(crate::scheduler::priority::STORE, move || {
                let mut tick = |done: usize, total: usize| {
                    crate::net::log(&format!("STORE shelf {}/{}", done, total));
                };
                if let Ok(rows) = crate::store::catalog(&mut tick)
                    && !rows.is_empty()
                {
                    post(
                        h,
                        WM_APP_SHELF,
                        Payload::Shelf(crate::store::NAME.to_string(), rows),
                    );
                }
            });
        }
        // Chocolatey is verified rather than trusted: a package name only
        // becomes a row once its manifest yields a real installer, and that
        // probe is ~220 small requests. It runs on its own thread so the two
        // shelves warm in parallel instead of queueing behind each other.
        let choco_on = !crate::source::load_settings()
            .disabled
            .iter()
            .any(|d| d == crate::choco::NAME);
        if choco_on && !crate::choco::is_complete() {
            let h = hwnd_usize;
            crate::scheduler::submit(crate::scheduler::priority::CHOCO, move || {
                let mut tick = |done: usize, total: usize| {
                    if done == total || done.is_multiple_of(8) {
                        crate::net::log(&format!("CHOCO shelf {}/{}", done, total));
                    }
                };
                // Nothing cached at all: paint the name list first, then spend
                // the verification time behind a shelf that is already usable.
                if crate::choco::cached().is_empty()
                    && let Ok(rows) = crate::choco::refresh_listing(&mut tick)
                    && !rows.is_empty()
                {
                    post(
                        h,
                        WM_APP_SHELF,
                        Payload::Shelf(crate::choco::NAME.to_string(), rows),
                    );
                }
                if let Ok(rows) = crate::choco::catalog(&mut tick)
                    && !rows.is_empty()
                {
                    // Everything this source did not return is a package that
                    // cannot be installed here, so it leaves the page too.
                    post(
                        h,
                        WM_APP_SHELF,
                        Payload::ShelfPrune(crate::choco::NAME.to_string(), rows),
                    );
                }
            });
        }
        // Scoop needs no verification round: its manifests carry the vendor
        // address and a SHA-256, so one 1.2 MB archive yields the shelf
        // directly. It still refreshes on its own thread — a cold start should
        // not wait for a download before the other five sources paint.
        let scoop_on = !crate::source::load_settings()
            .disabled
            .iter()
            .any(|d| d == crate::scoop::NAME);
        if scoop_on && !crate::scoop::is_fresh() {
            let h = hwnd_usize;
            crate::scheduler::submit(crate::scheduler::priority::SCOOP, move || {
                let mut tick = |done: usize, total: usize| {
                    if done == total || done.is_multiple_of(256) {
                        crate::net::log(&format!("SCOOP shelf {}/{}", done, total));
                    }
                };
                if let Ok(rows) = crate::scoop::refresh(&mut tick)
                    && !rows.is_empty()
                {
                    // Merge first, then drop whatever the new snapshot no
                    // longer carries — a manifest can disappear from the
                    // bucket between two refreshes.
                    post(
                        h,
                        WM_APP_SHELF,
                        Payload::Shelf(crate::scoop::NAME.to_string(), rows.clone()),
                    );
                    post(
                        h,
                        WM_APP_SHELF,
                        Payload::ShelfPrune(crate::scoop::NAME.to_string(), rows),
                    );
                }
            });
        }
    });
}
