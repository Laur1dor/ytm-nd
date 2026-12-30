use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

pub trait Api {
    fn page(&mut self, list: &str, token: Option<&str>, size: usize) -> Result<Page>;
    fn owns(&mut self, list: &str) -> Result<bool>;
    fn is_music(&mut self, id: &str) -> Result<bool>;
    fn insert(&mut self, list: &str, id: &str) -> Result<()>;
    fn music_likes(&mut self, full: bool) -> Result<HashSet<String>>;
    fn rating(&mut self, id: &str) -> Result<bool>;
    fn rate(&mut self, id: &str, liked: bool) -> Result<()>;
}

#[derive(Clone)]
pub struct Page {
    pub ids: Vec<String>,
    pub added_at: HashMap<String, i64>,
    pub next: Option<String>,
    /// Total playlist slots, including unavailable entries.
    pub total: Option<usize>,
}

pub struct Settings<'a> {
    pub dir: &'a Path,
    pub main: &'a str,
    pub youtube: bool,
    pub bridge: bool,
    pub dry: bool,
}

const PAGE_SIZE: usize = 50;
const CHECKPOINT_COUNT: usize = 50;
const MAX_LIKES_PAGES: usize = 5000 / PAGE_SIZE;
const MAX_PLAYLIST_PAGES: usize = 200;
const LM_CHECKPOINT: &str = "likes_checkpoint.json";
const LL_CHECKPOINT: &str = "youtube_likes_checkpoint.json";
const MUSIC_CHECKPOINT: &str = "music_likes_checkpoint.json";
const JOURNAL: &str = "music_bridge_pending.json";
const COMPLETED: &str = "music_bridge_completed.json";

pub fn valid_id(id: &str) -> bool {
    id.len() == 11
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .with_context(|| format!("Некорректный JSON: {}", path.display())),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("Чтение {}", path.display())),
    }
}

fn save_json(path: &Path, data: &impl Serialize) -> Result<()> {
    let mut bytes = serde_json::to_vec(data)?;
    bytes.push(b'\n');
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)?;
    }
    crate::atomic(path, &bytes).with_context(|| format!("Запись {}", path.display()))
}

#[derive(Deserialize, Serialize)]
struct Checkpoint<T = Vec<String>> {
    recent_liked_ids: T,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    latest_added: Option<i64>,
}

fn validate_checkpoint(ids: &[String], path: &Path) -> Result<()> {
    ensure!(
        !ids.is_empty() && ids.iter().all(|id| valid_id(id)),
        "Некорректный файл контрольных позиций: {}",
        path.display()
    );
    Ok(())
}

type Known = Checkpoint<HashSet<String>>;

fn checkpoint(path: &Path) -> Result<Option<Known>> {
    let Some(data) = read_json::<Checkpoint>(path)? else {
        return Ok(None);
    };
    validate_checkpoint(&data.recent_liked_ids, path)?;
    Ok(Some(Known {
        recent_liked_ids: data.recent_liked_ids.into_iter().collect(),
        latest_added: data.latest_added,
    }))
}

impl Checkpoint {
    fn save(&self, path: &Path, dry: bool) -> Result<()> {
        if !dry && !self.recent_liked_ids.is_empty() {
            save_json(
                path,
                &Checkpoint {
                    recent_liked_ids: &self.recent_liked_ids
                        [..self.recent_liked_ids.len().min(CHECKPOINT_COUNT)],
                    latest_added: self.latest_added,
                },
            )?;
        }
        Ok(())
    }
}

impl Known {
    fn contains(&self, id: &str) -> bool {
        self.recent_liked_ids.contains(id)
    }
}
// Cache LL pages across its two consumers. Each scan still stops at its own boundary.
#[derive(Default)]
struct Pages {
    ids: Vec<String>,
    added_at: HashMap<String, i64>,
    ends: Vec<usize>,
    next: Option<String>,
    seen: HashSet<String>,
    total: Option<usize>,
}

impl Pages {
    fn more(&self) -> bool {
        self.ends.is_empty() || self.next.is_some()
    }

    fn advance(&mut self, api: &mut impl Api, list: &str) -> Result<()> {
        let page = api
            .page(list, self.next.as_deref(), PAGE_SIZE)
            .with_context(|| format!("Чтение списка {list}"))?;
        let slots = (self.ends.len() + 1) * PAGE_SIZE;
        // A published total counts hidden slots, not just playable IDs. A broken
        // continuation must never become a valid, shorter Main snapshot.
        if let Some(total) = page.total {
            ensure!(
                self.total.is_none_or(|old| old == total),
                "Размер {list} изменился при чтении"
            );
            self.total = Some(total);
        }
        ensure!(page.ids.len() <= PAGE_SIZE, "Слишком много позиций {list}");
        ensure!(
            self.total.is_none_or(|total| total <= slots)
                || page.next.as_ref().is_some_and(|s| !s.is_empty()),
            "Неполная страница {list}"
        );
        let next = page
            .next
            .filter(|token| !token.is_empty() && self.total.is_none_or(|total| slots < total));
        if let Some(token) = &next {
            ensure!(
                self.seen.insert(token.clone()),
                "Повтор токена страницы {list}"
            );
        }
        self.added_at.extend(page.added_at);
        self.ids
            .extend(page.ids.into_iter().filter(|id| valid_id(id)));
        self.ends.push(self.ids.len());
        self.next = next;
        Ok(())
    }

    fn head(&mut self, api: &mut impl Api, list: &str) -> Result<()> {
        // Keep a hard quota bound when a whole page contains hidden slots.
        while self.ids.is_empty() && self.more() && self.ends.len() < 3 {
            self.advance(api, list)?;
        }
        Ok(())
    }

    fn checkpoint(&self, previous: Option<&Known>) -> Checkpoint {
        Checkpoint {
            recent_liked_ids: self.ids.iter().take(CHECKPOINT_COUNT).cloned().collect(),
            latest_added: self
                .added_at
                .values()
                .copied()
                .max()
                .max(previous.and_then(|k| k.latest_added)),
        }
    }

    fn scan(
        &mut self,
        api: &mut impl Api,
        list: &str,
        is_anchor: impl Fn(&str) -> bool,
        bootstrap: bool,
    ) -> Result<usize> {
        for page in 0..MAX_LIKES_PAGES {
            if page == self.ends.len() {
                if !self.more() {
                    break;
                }
                self.advance(api, list)?;
            }
            let start = if page == 0 { 0 } else { self.ends[page - 1] };
            let end = self.ends[page];
            let mut matches = self.ids[start..end]
                .iter()
                .enumerate()
                .filter(|(_, id)| is_anchor(id));
            let anchor = if bootstrap {
                matches.next()
            } else {
                matches.next_back()
            };
            if let Some((index, _)) = anchor {
                return Ok(start + index);
            }
        }
        bail!(
            "Не найдена контрольная позиция в {list}; перенос остановлен для защиты старой истории"
        )
    }
}

pub fn playlist(api: &mut impl Api, list: &str) -> Result<Vec<String>> {
    let mut pages = Pages::default();
    while pages.more() {
        ensure!(
            pages.ends.len() < MAX_PLAYLIST_PAGES,
            "Слишком большой список {list}"
        );
        pages.advance(api, list)?;
    }
    let mut seen = HashSet::new();
    pages.ids.retain(|id| seen.insert(id.clone()));
    Ok(pages.ids)
}

fn candidates<'a>(
    ids: &'a [String],
    known: Option<&'a Known>,
    times: &'a HashMap<String, i64>,
) -> impl Iterator<Item = &'a str> {
    let mut seen = HashSet::new();
    let mut behind_anchor = false;
    ids.iter().map(String::as_str).filter(move |id| {
        if !seen.insert(*id) {
            return false;
        }
        let Some(k) = known else { return true };
        if k.contains(id) {
            behind_anchor = true;
            return false;
        }
        // A relike can move a known ID above a concurrent new one. Accept
        // unseen items below it only with evidence of a newer addition.
        // On legacy checkpoints with no times, stop at the first anchor.
        match (k.latest_added, times.get(*id)) {
            (Some(last), Some(&t)) => t > last || (t == last && !behind_anchor),
            _ => !behind_anchor,
        }
    })
}

fn changed(pages: &Pages, known: Option<&Known>) -> bool {
    let Some(known) = known else { return true };
    let boundary = pages
        .ids
        .iter()
        .rposition(|id| known.contains(id))
        .unwrap_or(pages.ids.len());
    candidates(&pages.ids[..boundary], Some(known), &pages.added_at)
        .next()
        .is_some()
}

pub fn probe(api: &mut impl Api, cfg: &Settings<'_>) -> Result<bool> {
    if cfg.bridge && cfg.dir.join(JOURNAL).try_exists()? {
        return Ok(true);
    }
    let Some(lm) = checkpoint(&cfg.dir.join(LM_CHECKPOINT))? else {
        return Ok(true);
    };
    let mut pages = Pages::default();
    pages.head(api, "LM")?;
    if changed(&pages, Some(&lm)) {
        return Ok(true);
    }
    if cfg.youtube || cfg.bridge {
        let mut pages = Pages::default();
        pages.head(api, "LL")?;
        if cfg.youtube && changed(&pages, checkpoint(&cfg.dir.join(LL_CHECKPOINT))?.as_ref()) {
            return Ok(true);
        }
        if cfg.bridge
            && changed(
                &pages,
                checkpoint(&cfg.dir.join(MUSIC_CHECKPOINT))?.as_ref(),
            )
        {
            return Ok(true);
        }
    }
    Ok(false)
}
fn music(api: &mut impl Api, cache: &mut HashMap<String, bool>, id: &str) -> Result<bool> {
    if let Some(&answer) = cache.get(id) {
        return Ok(answer);
    }
    let answer = api
        .is_music(id)
        .with_context(|| format!("Классификация {id}"))?;
    cache.insert(id.to_owned(), answer);
    Ok(answer)
}

fn confirm(mut check: impl FnMut() -> Result<bool>) -> Result<bool> {
    for attempt in 0..5 {
        if attempt != 0 {
            std::thread::sleep(Duration::from_secs(2));
        }
        if check()? {
            return Ok(true);
        }
    }
    Ok(false)
}

#[derive(Default)]
struct Main {
    members: Option<HashSet<String>>,
    owned: bool,
}

impl Main {
    fn load_members(&mut self, api: &mut impl Api, list: &str) -> Result<()> {
        if !self.owned {
            ensure!(
                api.owns(list)?,
                "Авторизованный аккаунт не владеет плейлистом Main"
            );
            self.owned = true;
        }
        if self.members.is_none() {
            self.members = Some(playlist(api, list)?.into_iter().collect());
        }
        Ok(())
    }

    fn insert(api: &mut impl Api, cfg: &Settings<'_>, missing: &[String]) -> Result<()> {
        for id in missing.iter().rev() {
            if !cfg.dry {
                api.insert(cfg.main, id)
                    .with_context(|| format!("Добавление {id} в Main"))?;
                ensure!(
                    confirm(|| {
                        let page = api.page(cfg.main, None, 1)?;
                        Ok(page.ids.first().is_some_and(|first| first == id))
                    })?,
                    "Новый трек {id} не оказался первым в Main"
                );
            }
        }
        Ok(())
    }

    fn prepare(
        &mut self,
        api: &mut impl Api,
        cfg: &Settings<'_>,
        pages: &mut Pages,
        list: &str,
        classification: &mut HashMap<String, bool>,
    ) -> Result<Plan> {
        let path = cfg.dir.join(if list == "LM" {
            LM_CHECKPOINT
        } else {
            LL_CHECKPOINT
        });
        let known = checkpoint(&path)?;
        if list == "LL" && known.is_none() {
            pages.head(api, list)?;
            return Ok(Plan {
                next: pages.checkpoint(None),
                missing: vec![],
            });
        }
        let anchor = if let Some(known) = &known {
            pages.scan(api, list, |id| known.contains(id), false)?
        } else {
            // Bootstrap only against the existing Main, before inserting anything.
            self.load_members(api, cfg.main)?;
            let members = self.members.as_ref().unwrap();
            pages.scan(api, list, |id| members.contains(id), true)?
        };
        let mut missing = Vec::new();
        let mut candidates =
            candidates(&pages.ids[..anchor], known.as_ref(), &pages.added_at).peekable();
        if candidates.peek().is_some() {
            self.load_members(api, cfg.main)?;
            let members = self.members.as_ref().unwrap();
            for id in candidates.filter(|id| !members.contains(*id)) {
                if list == "LM" || music(api, classification, id)? {
                    missing.push(id.to_owned());
                }
            }
        }
        if known.is_none() && !missing.is_empty() {
            // A partial first run must still have the original overlap.
            let marker = &pages.ids[anchor];
            Checkpoint {
                recent_liked_ids: vec![marker.clone()],
                latest_added: pages.added_at.get(marker).copied(),
            }
            .save(&path, cfg.dry)?;
        }
        Ok(Plan {
            next: pages.checkpoint(known.as_ref()),
            missing,
        })
    }
}

struct Plan {
    next: Checkpoint,
    missing: Vec<String>,
}

// Keep LM order on common recordings. Splice LL-only recordings around
// their neighbours, then use Google addition times for disjoint sources.
// Sorting is stable for likes made in the same second.
fn merge(lm: &[String], ll: &[String], lm_pages: &Pages, ll_pages: &Pages) -> Vec<String> {
    let primary: HashSet<_> = lm.iter().collect();
    let positions: HashMap<_, _> = ll.iter().enumerate().map(|(i, id)| (id, i)).collect();
    let mut ids = Vec::with_capacity(lm.len() + ll.len());
    let mut cursor = 0;
    for id in lm {
        if let Some(&i) = positions.get(id)
            && i >= cursor
        {
            ids.extend(
                ll[cursor..i]
                    .iter()
                    .filter(|v| !primary.contains(*v))
                    .cloned(),
            );
            cursor = i + 1;
        }
        ids.push(id.clone());
    }
    ids.extend(
        ll[cursor..]
            .iter()
            .filter(|v| !primary.contains(*v))
            .cloned(),
    );
    let added = |id: &String| {
        lm_pages
            .added_at
            .get(id)
            .or_else(|| ll_pages.added_at.get(id))
            .copied()
    };
    if ids.iter().all(|id| added(id).is_some()) {
        ids.sort_by_cached_key(|id| std::cmp::Reverse(added(id)));
    }
    ids
}

#[derive(Deserialize, Serialize)]
struct Batch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    latest_added: Option<i64>,
    recent_liked_ids: Vec<String>,
    items: Vec<Item>,
}

#[derive(Deserialize, Serialize)]
struct Item {
    #[serde(rename = "videoId")]
    id: String,
    phase: Phase,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Pending,
    RestoreLike,
    Done,
}

fn finish_bridge(api: &mut impl Api, cfg: &Settings<'_>, mut batch: Batch) -> Result<()> {
    let path = cfg.dir.join(JOURNAL);
    validate_checkpoint(&batch.recent_liked_ids, &path)?;
    let mut seen = HashSet::new();
    let boundary: HashSet<_> = batch.recent_liked_ids.iter().collect();
    ensure!(
        !batch.items.is_empty()
            && batch.items.iter().all(|item| valid_id(&item.id)
                && seen.insert(&item.id)
                && boundary.contains(&item.id)),
        "Некорректный журнал Music bridge: {}",
        path.display()
    );
    if cfg.dry {
        return Ok(());
    }

    let mut known = None;
    for index in 0..batch.items.len() {
        let id = batch.items[index].id.clone();
        let unlike = match batch.items[index].phase {
            Phase::Done => continue,
            Phase::RestoreLike => {
                // A failed acknowledgement may follow a successful restore.
                // Re-read Music before any new POST.
                if api.music_likes(true)?.contains(&id) {
                    batch.items[index].phase = Phase::Done;
                    save_json(&path, &batch)?;
                    continue;
                }
                false
            }
            Phase::Pending => {
                if known.is_none() {
                    known = Some(api.music_likes(true)?);
                }
                if known.as_ref().unwrap().contains(&id) || !api.rating(&id)? {
                    batch.items[index].phase = Phase::Done;
                    save_json(&path, &batch)?;
                    continue;
                }
                batch.items[index].phase = Phase::RestoreLike;
                save_json(&path, &batch)?;
                true
            }
        };
        // Restore the user's like even when the outcome of the unlike is unknown.
        let unlike_result = if unlike { api.rate(&id, false) } else { Ok(()) };
        api.rate(&id, true)
            .with_context(|| format!("Восстановление лайка {id}"))?;
        unlike_result.with_context(|| format!("Снятие лайка {id}"))?;
        ensure!(
            confirm(|| Ok(api.music_likes(false)?.contains(&id)))?,
            "Music bridge: появление {id} в LM не подтверждено"
        );
        batch.items[index].phase = Phase::Done;
        save_json(&path, &batch)?;
    }
    Checkpoint {
        recent_liked_ids: batch.recent_liked_ids,
        latest_added: batch.latest_added,
    }
    .save(&cfg.dir.join(MUSIC_CHECKPOINT), false)?;
    fs::rename(&path, cfg.dir.join(COMPLETED)).context("Завершение журнала Music bridge")?;
    Ok(())
}

fn bridge(
    api: &mut impl Api,
    cfg: &Settings<'_>,
    ll: &mut Pages,
    classification: &mut HashMap<String, bool>,
) -> Result<()> {
    let path = cfg.dir.join(MUSIC_CHECKPOINT);
    let Some(known) = checkpoint(&path)? else {
        ll.head(api, "LL")?;
        return ll.checkpoint(None).save(&path, cfg.dry);
    };
    let anchor = ll.scan(api, "LL", |id| known.contains(id), false)?;
    let mut items = Vec::new();
    for id in candidates(&ll.ids[..anchor], Some(&known), &ll.added_at) {
        if music(api, classification, id)? {
            items.push(Item {
                id: id.to_owned(),
                phase: Phase::Pending,
            });
        }
    }
    if cfg.dry {
        println!(
            "Music: new musical candidates={} (preview only)",
            items.len()
        );
    }
    if cfg.dry || items.is_empty() {
        return ll.checkpoint(Some(&known)).save(&path, cfg.dry);
    }
    items.reverse();
    let batch = Batch {
        // Keep proof of the complete batch until every rating is confirmed.
        // Only the final durable checkpoint is limited to 50 IDs.
        latest_added: ll.checkpoint(Some(&known)).latest_added,
        recent_liked_ids: ll.ids.clone(),
        items,
    };
    save_json(&cfg.dir.join(JOURNAL), &batch)?;
    finish_bridge(api, cfg, batch)
}

/// Return planned or confirmed additions to Main, newest first.
/// A pending Music bridge batch is repaired before reading the Data API.
pub fn run(api: &mut impl Api, cfg: &Settings<'_>) -> Result<Vec<String>> {
    let mut resume = false;
    if cfg.bridge
        && let Some(batch) = read_json(&cfg.dir.join(JOURNAL))?
    {
        finish_bridge(api, cfg, batch)?;
        resume = true;
    }

    let mut ll = Pages::default();
    let mut lm = Pages::default();
    let mut main = Main::default();
    let mut classification = HashMap::new();
    let ll_plan = if cfg.youtube {
        main.prepare(api, cfg, &mut ll, "LL", &mut classification)
            .map(Some)
    } else {
        Ok(None)
    };
    let lm_plan = main.prepare(api, cfg, &mut lm, "LM", &mut classification);
    let from_lm = lm_plan.as_ref().map_or(&[][..], |p| p.missing.as_slice());
    let from_ll = ll_plan
        .as_ref()
        .ok()
        .and_then(Option::as_ref)
        .map_or(&[][..], |p| p.missing.as_slice());
    let additions = merge(from_lm, from_ll, &lm, &ll);
    // Without dates or shared IDs the two sources are independent. Retain
    // LM progress if an unrelated LL insert fails. Stop a linked batch on
    // its first ambiguous write, then reconcile membership on the next pass.
    let independent = !from_ll.is_empty()
        && !from_lm.is_empty()
        && additions.len() == from_lm.len() + from_ll.len()
        && lm.added_at.is_empty()
        && ll.added_at.is_empty();
    let ll_write = if independent {
        let result = Main::insert(api, cfg, from_ll);
        Main::insert(api, cfg, from_lm)?;
        result
    } else {
        Main::insert(api, cfg, &additions)
    };
    if independent && let Err(error) = ll_write {
        lm_plan?.next.save(&cfg.dir.join(LM_CHECKPOINT), cfg.dry)?;
        return Err(error);
    }
    ll_write?;
    if let Ok(Some(ref plan)) = ll_plan {
        plan.next.save(&cfg.dir.join(LL_CHECKPOINT), cfg.dry)?;
    }
    lm_plan?.next.save(&cfg.dir.join(LM_CHECKPOINT), cfg.dry)?;
    ll_plan?;
    if cfg.bridge && !(cfg.dry && resume) {
        bridge(api, cfg, &mut ll, &mut classification)?;
    }
    Ok(additions)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    const A: &str = "AAAAAAAAAAA";
    const B: &str = "BBBBBBBBBBB";
    const C: &str = "CCCCCCCCCCC";
    const D: &str = "DDDDDDDDDDD";
    const E: &str = "EEEEEEEEEEE";

    #[derive(Default)]
    struct Mock {
        lists: HashMap<String, Vec<String>>,
        reads: Vec<(String, Option<String>, usize)>,
        ownership_checks: usize,
        forbidden_main: bool,
        music: HashSet<String>,
        classified: Vec<String>,
        music_liked: HashSet<String>,
        music_reads: Vec<bool>,
        unliked: HashSet<String>,
        dates: HashMap<String, HashMap<String, i64>>,
        rated: Vec<(String, bool)>,
        inserted: Vec<String>,
        fail_insert: Option<&'static str>,
        insert_before_failure: bool,
        fail_classify: bool,
        fail_restore: bool,
        ambiguous_unlike: bool,
        fail_read: Option<&'static str>,
        drop_token: bool,
        change_total: bool,
        loop_page: bool,
        final_token: bool,
        require_in_main: bool,
    }

    impl Mock {
        fn list(&mut self, list: &str, ids: &[&str]) {
            self.lists.insert(list.to_owned(), strings(ids));
        }

        fn calls(&self, list: &str, size: usize) -> usize {
            self.reads
                .iter()
                .filter(|(l, _, s)| l == list && *s == size)
                .count()
        }
    }

    impl Api for Mock {
        fn page(&mut self, list: &str, token: Option<&str>, size: usize) -> Result<Page> {
            self.reads
                .push((list.to_owned(), token.map(str::to_owned), size));
            ensure!(Some(list) != self.fail_read, "read failed");
            if self.loop_page {
                return Ok(Page {
                    added_at: HashMap::new(),
                    ids: strings(&[A]),
                    next: Some("repeat".into()),
                    total: None,
                });
            }
            let ids = self.lists.get(list).map_or(&[][..], Vec::as_slice);
            let start = token.map_or(0, |token| token.parse::<usize>().unwrap());
            let end = (start + size).min(ids.len());
            Ok(Page {
                added_at: self.dates.get(list).cloned().unwrap_or_default(),
                ids: ids[start..end].to_vec(),
                next: (!self.drop_token && (end < ids.len() || self.final_token))
                    .then(|| end.to_string()),
                total: Some(ids.len() + usize::from(self.change_total && token.is_some())),
            })
        }

        fn owns(&mut self, list: &str) -> Result<bool> {
            assert_eq!(list, "Main");
            self.ownership_checks += 1;
            Ok(!self.forbidden_main)
        }

        fn is_music(&mut self, id: &str) -> Result<bool> {
            self.classified.push(id.to_owned());
            ensure!(!self.fail_classify, "classification failed");
            Ok(self.music.contains(id))
        }

        fn insert(&mut self, list: &str, id: &str) -> Result<()> {
            let fail = Some(id) == self.fail_insert;
            if !fail || self.insert_before_failure {
                self.inserted.push(id.to_owned());
                self.lists
                    .entry(list.to_owned())
                    .or_default()
                    .insert(0, id.to_owned());
            }
            ensure!(!fail, "insert failed");
            Ok(())
        }

        fn music_likes(&mut self, full: bool) -> Result<HashSet<String>> {
            self.music_reads.push(full);
            Ok(self.music_liked.clone())
        }

        fn rating(&mut self, id: &str) -> Result<bool> {
            Ok(!self.unliked.contains(id))
        }

        fn rate(&mut self, id: &str, liked: bool) -> Result<()> {
            if self.require_in_main {
                assert!(self.lists["Main"].iter().any(|track| track == id));
            }
            self.rated.push((id.to_owned(), liked));
            if liked {
                ensure!(!self.fail_restore, "restore failed");
                self.music_liked.insert(id.to_owned());
            } else {
                self.music_liked.remove(id);
                ensure!(!self.ambiguous_unlike, "unlike response lost");
            }
            Ok(())
        }
    }

    fn strings(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|id| (*id).to_owned()).collect()
    }

    fn cfg(dir: &Path) -> Settings<'_> {
        Settings {
            dir,
            main: "Main",
            youtube: false,
            bridge: false,
            dry: false,
        }
    }

    fn seed(dir: &Path, file: &str, ids: &[&str]) {
        Checkpoint {
            recent_liked_ids: strings(ids),
            latest_added: None,
        }
        .save(&dir.join(file), false)
        .unwrap();
    }

    fn stored(dir: &Path, file: &str) -> Vec<String> {
        read_json::<Checkpoint>(&dir.join(file))
            .unwrap()
            .unwrap()
            .recent_liked_ids
    }

    #[test]
    fn hidden_old_like_is_not_a_new_track_or_a_music_write() {
        for has_time in [false, true] {
            let dir = tempdir().unwrap();
            let mut cfg = cfg(dir.path());
            cfg.youtube = true;
            cfg.bridge = true;
            let mut api = Mock::default();
            api.list("LM", &[A, C]);
            api.list("LL", &[A, "", C]);
            api.list("Main", &[A, C]);
            api.music.insert(B.into());
            seed(cfg.dir, LM_CHECKPOINT, &[A, C]);
            if has_time {
                api.dates
                    .insert("LL".into(), HashMap::from([(A.into(), 30), (C.into(), 10)]));
            }
            run(&mut api, &cfg).unwrap();
            api.list("LL", &[A, B, C]);
            if has_time {
                api.dates.get_mut("LL").unwrap().insert(B.into(), 20);
            }
            assert!(!probe(&mut api, &cfg).unwrap());
            assert!(run(&mut api, &cfg).unwrap().is_empty());
            assert!(api.rated.is_empty() && api.classified.is_empty() && api.inserted.is_empty());
        }
    }

    #[test]
    fn moved_anchor_does_not_hide_a_concurrent_new_like() {
        let dir = tempdir().unwrap();
        let cfg = cfg(dir.path());
        let mut api = Mock::default();
        api.list("LM", &[A, C]);
        api.list("Main", &[A, C]);
        seed(cfg.dir, LM_CHECKPOINT, &[A, C]);
        api.dates
            .insert("LM".into(), HashMap::from([(A.into(), 30), (C.into(), 10)]));
        run(&mut api, &cfg).unwrap();
        api.list("LM", &[A, B, D, C]);
        api.dates.insert(
            "LM".into(),
            HashMap::from([
                (A.into(), 50),
                (B.into(), 40),
                (D.into(), 20),
                (C.into(), 10),
            ]),
        );
        assert!(probe(&mut api, &cfg).unwrap());
        assert_eq!(run(&mut api, &cfg).unwrap(), [B]);
        assert_eq!(api.inserted, [B]);
        assert!(!probe(&mut api, &cfg).unwrap());
    }

    #[test]
    fn equal_second_like_above_existing_anchor_and_removal_of_newest() {
        let dir = tempdir().unwrap();
        let cfg = cfg(dir.path());
        let mut api = Mock::default();
        api.list("LM", &[A, C]);
        api.list("Main", &[A, C]);
        seed(cfg.dir, LM_CHECKPOINT, &[A, C]);
        api.dates
            .insert("LM".into(), HashMap::from([(A.into(), 30), (C.into(), 10)]));
        run(&mut api, &cfg).unwrap();
        api.list("LM", &[B, A, C]);
        api.dates.insert(
            "LM".into(),
            HashMap::from([(B.into(), 30), (A.into(), 30), (C.into(), 10)]),
        );
        assert_eq!(run(&mut api, &cfg).unwrap(), [B]);
        api.list("LM", &[D, C]);
        api.dates
            .insert("LM".into(), HashMap::from([(D.into(), 20), (C.into(), 10)]));
        assert!(!probe(&mut api, &cfg).unwrap());
        assert!(run(&mut api, &cfg).unwrap().is_empty());
        assert_eq!(api.lists["Main"], [B, A, C]);
    }

    #[test]
    fn overlap_does_not_reverse_the_music_sequence() {
        let dir = tempdir().unwrap();
        let mut cfg = cfg(dir.path());
        cfg.youtube = true;
        for key in [LL_CHECKPOINT, LM_CHECKPOINT] {
            seed(cfg.dir, key, &[C]);
        }
        let mut api = Mock::default();
        api.music.insert(A.into());
        api.list("LL", &[A, C]);
        api.list("LM", &[A, B, C]);
        api.list("Main", &[C]);
        assert_eq!(run(&mut api, &cfg).unwrap(), [A, B]);
        assert_eq!(api.inserted, [B, A]);
        assert_eq!(api.lists["Main"], [A, B, C]);
    }

    #[test]
    fn sources_merge_by_actual_addition_time_and_no_duplicates() {
        let dir = tempdir().unwrap();
        let mut cfg = cfg(dir.path());
        cfg.youtube = true;
        for key in [LL_CHECKPOINT, LM_CHECKPOINT] {
            seed(cfg.dir, key, &[E]);
        }
        let mut api = Mock::default();
        api.music.extend(strings(&[A, C, D]));
        api.list("LL", &[A, C, D, E]);
        api.list("LM", &[B, C, E]);
        api.list("Main", &[E]);
        api.dates.insert(
            "LM".into(),
            HashMap::from([(B.into(), 30), (C.into(), 20), (E.into(), 1)]),
        );
        api.dates.insert(
            "LL".into(),
            HashMap::from([
                (A.into(), 40),
                (C.into(), 20),
                (D.into(), 10),
                (E.into(), 1),
            ]),
        );
        assert_eq!(run(&mut api, &cfg).unwrap(), [A, B, C, D]);
        assert_eq!(api.inserted, [D, C, B, A]);
        assert_eq!(api.lists["Main"], [A, B, C, D, E]);
        assert!(!probe(&mut api, &cfg).unwrap());
    }

    #[test]
    fn interrupted_restore_already_visible_is_not_posted_twice() {
        let dir = tempdir().unwrap();
        let mut cfg = cfg(dir.path());
        cfg.bridge = true;
        for key in [LM_CHECKPOINT, MUSIC_CHECKPOINT] {
            seed(cfg.dir, key, &[C]);
        }
        let mut api = Mock {
            ambiguous_unlike: true,
            ..Mock::default()
        };
        api.list("LM", &[C]);
        api.list("LL", &[A, C]);
        api.music.insert(A.into());
        assert!(run(&mut api, &cfg).is_err());
        assert!(api.music_liked.contains(A));
        assert!(run(&mut api, &cfg).unwrap().is_empty());
        assert_eq!(api.rated, [(A.into(), false), (A.into(), true)]);
        assert!(!cfg.dir.join(JOURNAL).exists());
        assert_eq!(stored(cfg.dir, MUSIC_CHECKPOINT), [A, C]);
    }

    #[test]
    fn bootstrap_recovers_after_partial_write() {
        let dir = tempdir().unwrap();
        let cfg = cfg(dir.path());
        let mut api = Mock {
            fail_insert: Some(A),
            ..Mock::default()
        };
        api.list("LM", &[A, B, C, D]);
        api.list("Main", &[C, D, E]);
        assert!(run(&mut api, &cfg).is_err());
        assert_eq!(stored(cfg.dir, LM_CHECKPOINT), [C]);
        assert_eq!(api.lists["Main"], [B, C, D, E]);
        api.fail_insert = None;
        assert_eq!(run(&mut api, &cfg).unwrap(), [A]);
        assert_eq!(api.lists["Main"], [A, B, C, D, E]);
        assert_eq!(api.inserted, [B, A]);
        assert!(!probe(&mut api, &cfg).unwrap());
    }

    #[test]
    fn no_anchor_prevents_history_import_and_ownership_is_required() {
        let dir = tempdir().unwrap();
        let cfg = cfg(dir.path());
        let mut api = Mock::default();
        api.list("LM", &[A, B]);
        api.list("Main", &[C]);
        assert!(
            run(&mut api, &cfg)
                .unwrap_err()
                .to_string()
                .contains("контрольная позиция")
        );
        assert!(!cfg.dir.join(LM_CHECKPOINT).exists());
        seed(cfg.dir, LM_CHECKPOINT, &[B]);
        api.forbidden_main = true;
        assert!(run(&mut api, &cfg).is_err());
        assert!(api.inserted.is_empty());
        assert_eq!(stored(cfg.dir, LM_CHECKPOINT), [B]);
    }

    #[test]
    fn removed_and_manually_added_likes_do_not_duplicate_or_remove_main_items() {
        let dir = tempdir().unwrap();
        let cfg = cfg(dir.path());
        seed(cfg.dir, LM_CHECKPOINT, &[A, C]);
        let mut api = Mock::default();
        api.list("LM", &[D, D, B, C, E]);
        api.list("Main", &[D, A, C]);
        assert_eq!(run(&mut api, &cfg).unwrap(), [B]);
        assert_eq!(api.lists["Main"], [B, D, A, C]);
        api.reads.clear();
        assert!(run(&mut api, &cfg).unwrap().is_empty());
        assert_eq!(api.reads, [("LM".into(), None, PAGE_SIZE)]);
    }

    #[test]
    fn ll_and_bridge_bootstrap_in_one_read_without_importing_history() {
        let dir = tempdir().unwrap();
        let mut cfg = cfg(dir.path());
        cfg.youtube = true;
        cfg.bridge = true;
        cfg.dry = true;
        seed(cfg.dir, LM_CHECKPOINT, &[C]);
        let mut api = Mock::default();
        api.list("LM", &[C]);
        api.list("LL", &[A, B, C]);
        assert!(run(&mut api, &cfg).unwrap().is_empty());
        assert!(!cfg.dir.join(LL_CHECKPOINT).exists());
        assert!(!cfg.dir.join(MUSIC_CHECKPOINT).exists());
        cfg.dry = false;
        api.reads.clear();
        assert!(run(&mut api, &cfg).unwrap().is_empty());
        assert_eq!(stored(cfg.dir, LL_CHECKPOINT), [A, B, C]);
        assert_eq!(stored(cfg.dir, MUSIC_CHECKPOINT), [A, B, C]);
        assert_eq!(api.calls("LL", PAGE_SIZE), 1);
        assert!(api.classified.is_empty() && api.rated.is_empty() && api.inserted.is_empty());
    }

    #[test]
    fn merged_sources_classify_once_and_main_precedes_bridge() {
        let dir = tempdir().unwrap();
        let mut cfg = cfg(dir.path());
        cfg.youtube = true;
        cfg.bridge = true;
        for file in [LL_CHECKPOINT, LM_CHECKPOINT, MUSIC_CHECKPOINT] {
            seed(cfg.dir, file, &[C]);
        }
        let mut api = Mock {
            require_in_main: true,
            ..Mock::default()
        };
        api.list("LL", &[A, A, B, D, C, E]);
        api.list("LM", &[A, C]);
        api.list("Main", &[C]);
        api.music.extend(strings(&[A, B, E]));
        api.music_liked.insert(C.into());
        assert_eq!(run(&mut api, &cfg).unwrap(), [A, B]);
        assert_eq!(api.lists["Main"], [A, B, C]);
        assert_eq!(api.inserted, [B, A]);
        assert_eq!(api.classified, [A, B, D]);
        assert_eq!(
            api.rated,
            [
                (B.into(), false),
                (B.into(), true),
                (A.into(), false),
                (A.into(), true)
            ]
        );
        assert_eq!(api.calls("LL", PAGE_SIZE), 1);
        assert_eq!(api.calls("Main", PAGE_SIZE), 1);
        assert_eq!(api.ownership_checks, 1);
        assert_eq!(api.music_reads, [true, false, false]);
        assert!(stored(cfg.dir, LL_CHECKPOINT).contains(&D.to_owned()));
        assert!(run(&mut api, &cfg).unwrap().is_empty());
        assert_eq!(api.rated.len(), 4);
    }

    #[test]
    fn classification_failure_preserves_cursor_and_lm_still_runs() {
        let dir = tempdir().unwrap();
        let mut cfg = cfg(dir.path());
        cfg.youtube = true;
        seed(cfg.dir, LL_CHECKPOINT, &[C]);
        seed(cfg.dir, LM_CHECKPOINT, &[C]);
        let mut api = Mock {
            fail_classify: true,
            ..Mock::default()
        };
        api.list("LL", &[A, C]);
        api.list("LM", &[B, C]);
        api.list("Main", &[C]);
        assert!(run(&mut api, &cfg).is_err());
        assert_eq!(stored(cfg.dir, LM_CHECKPOINT), [B, C]);
        assert_eq!(stored(cfg.dir, LL_CHECKPOINT), [C]);
        assert_eq!(api.inserted, [B]);
        assert!(run(&mut api, &cfg).is_err());
    }

    #[test]
    fn ambiguous_main_insert_is_not_replayed_by_lm_or_next_run() {
        let dir = tempdir().unwrap();
        let mut cfg = cfg(dir.path());
        cfg.youtube = true;
        seed(cfg.dir, LL_CHECKPOINT, &[C]);
        seed(cfg.dir, LM_CHECKPOINT, &[C]);
        let mut api = Mock {
            fail_insert: Some(A),
            insert_before_failure: true,
            ..Mock::default()
        };
        api.music.insert(A.into());
        api.list("LL", &[A, C]);
        api.list("LM", &[A, C]);
        api.list("Main", &[C]);
        assert!(run(&mut api, &cfg).is_err());
        assert_eq!(stored(cfg.dir, LL_CHECKPOINT), [C]);
        api.fail_insert = None;
        assert!(run(&mut api, &cfg).unwrap().is_empty());
        assert_eq!(api.inserted, [A]);
    }

    #[test]
    fn incomplete_or_moving_main_does_not_authorize_an_insert() {
        for drop_token in [true, false] {
            let dir = tempdir().unwrap();
            let cfg = cfg(dir.path());
            let mut api = Mock {
                drop_token,
                change_total: !drop_token,
                ..Mock::default()
            };
            api.list("LM", &[A, C]);
            api.list("Main", &[C; 51]);
            seed(cfg.dir, LM_CHECKPOINT, &[C]);
            assert!(run(&mut api, &cfg).is_err());
            assert!(api.inserted.is_empty());
            assert_eq!(stored(cfg.dir, LM_CHECKPOINT), [C]);
        }
    }

    #[test]
    fn failed_ll_never_relikes_even_after_lm_success() {
        let dir = tempdir().unwrap();
        let mut cfg = cfg(dir.path());
        cfg.youtube = true;
        cfg.bridge = true;
        for key in [MUSIC_CHECKPOINT, LM_CHECKPOINT, LL_CHECKPOINT] {
            seed(cfg.dir, key, &[C]);
        }
        let mut api = Mock {
            fail_insert: Some(A),
            ..Mock::default()
        };
        api.music.insert(A.into());
        api.list("LL", &[A, C]);
        api.list("LM", &[B, C]);
        api.list("Main", &[C]);
        assert!(run(&mut api, &cfg).is_err());
        assert!(api.rated.is_empty());
        assert_eq!(stored(cfg.dir, MUSIC_CHECKPOINT), [C]);
        assert_eq!(stored(cfg.dir, LL_CHECKPOINT), [C]);
        assert_eq!(stored(cfg.dir, LM_CHECKPOINT), [B, C]);
    }

    #[test]
    fn probe_reads_only_heads_and_detects_bridge_backlog() {
        let dir = tempdir().unwrap();
        let mut cfg = cfg(dir.path());
        cfg.youtube = true;
        cfg.bridge = true;
        for (file, ids) in [
            (LM_CHECKPOINT, &[C][..]),
            (LL_CHECKPOINT, &[A, C]),
            (MUSIC_CHECKPOINT, &[C]),
        ] {
            seed(cfg.dir, file, ids);
        }
        let mut api = Mock::default();
        api.list("LM", &[C]);
        api.list("LL", &["", A, B, C, E]);
        assert!(probe(&mut api, &cfg).unwrap());
        assert_eq!(
            api.reads,
            [
                ("LM".into(), None, PAGE_SIZE),
                ("LL".into(), None, PAGE_SIZE)
            ]
        );
        assert!(api.music_reads.is_empty());
        api.list("LL", &[A, C, E]);
        seed(cfg.dir, MUSIC_CHECKPOINT, &[A, C]);
        assert!(!probe(&mut api, &cfg).unwrap());
    }

    #[test]
    fn hidden_pages_use_slot_budget_and_reported_total() {
        let dir = tempdir().unwrap();
        let cfg = cfg(dir.path());
        let mut api = Mock {
            final_token: true,
            ..Mock::default()
        };
        let mut liked = vec![""; PAGE_SIZE * 2];
        liked.extend([A, C, E]);
        api.list("LM", &liked);
        api.list("Main", &[C]);
        seed(cfg.dir, LM_CHECKPOINT, &[C]);
        assert!(probe(&mut api, &cfg).unwrap());
        assert_eq!(api.calls("LM", PAGE_SIZE), 3);
        api.reads.clear();
        assert_eq!(run(&mut api, &cfg).unwrap(), [A]);
        assert_eq!(api.calls("LM", PAGE_SIZE), 3);
        api.loop_page = true;
        api.reads.clear();
        assert!(playlist(&mut api, "Main").is_err());
        assert_eq!(api.calls("Main", PAGE_SIZE), 2);
    }

    #[test]
    fn like_scan_stops_after_5000_slots() {
        let dir = tempdir().unwrap();
        let cfg = cfg(dir.path());
        let mut api = Mock::default();
        let mut liked = vec![""; MAX_LIKES_PAGES * PAGE_SIZE];
        liked.push(C);
        api.list("LM", &liked);
        seed(cfg.dir, LM_CHECKPOINT, &[C]);
        assert!(run(&mut api, &cfg).is_err());
        assert_eq!(api.calls("LM", PAGE_SIZE), MAX_LIKES_PAGES);
        assert!(api.inserted.is_empty());
    }

    #[test]
    fn existing_or_removed_music_likes_are_skipped_and_dry_run_changes_nothing() {
        let dir = tempdir().unwrap();
        let mut cfg = cfg(dir.path());
        cfg.bridge = true;
        seed(cfg.dir, LM_CHECKPOINT, &[C]);
        seed(cfg.dir, MUSIC_CHECKPOINT, &[C]);
        let mut api = Mock::default();
        api.list("LM", &[C]);
        api.list("LL", &[A, B, D, C, E]);
        api.music.extend(strings(&[A, B, D, E]));
        api.unliked.insert(D.into());
        api.music_liked.insert(B.into());
        cfg.dry = true;
        assert!(run(&mut api, &cfg).unwrap().is_empty());
        assert_eq!(stored(cfg.dir, MUSIC_CHECKPOINT), [C]);
        assert!(!cfg.dir.join(JOURNAL).exists());
        assert!(api.music_reads.is_empty() && api.rated.is_empty());
        cfg.dry = false;
        assert!(run(&mut api, &cfg).unwrap().is_empty());
        assert_eq!(api.rated, [(A.into(), false), (A.into(), true)]);
        assert!(api.inserted.is_empty());
        assert_eq!(stored(cfg.dir, MUSIC_CHECKPOINT), [A, B, D, C, E]);
    }

    #[test]
    fn failed_restore_is_repaired_before_data_api_reads_using_compatible_json() {
        let dir = tempdir().unwrap();
        let mut cfg = cfg(dir.path());
        cfg.bridge = true;
        seed(cfg.dir, LM_CHECKPOINT, &[C]);
        seed(cfg.dir, MUSIC_CHECKPOINT, &[C]);
        let mut api = Mock {
            fail_restore: true,
            ..Mock::default()
        };
        api.list("LM", &[C]);
        api.list("LL", &[A, C]);
        api.music.insert(A.into());
        assert!(run(&mut api, &cfg).is_err());
        let saved: serde_json::Value = read_json(&cfg.dir.join(JOURNAL)).unwrap().unwrap();
        assert_eq!(
            saved,
            serde_json::json!({
                "recent_liked_ids": [A, C],
                "items": [{"videoId": A, "phase": "restore_like"}]
            })
        );
        assert_eq!(stored(cfg.dir, MUSIC_CHECKPOINT), [C]);
        api.fail_restore = false;
        api.fail_read = Some("LM");
        api.music_reads.clear();
        api.reads.clear();
        assert!(probe(&mut api, &cfg).unwrap());
        assert!(api.reads.is_empty());
        assert!(run(&mut api, &cfg).is_err());
        assert_eq!(
            api.rated,
            [(A.into(), false), (A.into(), true), (A.into(), true)]
        );
        assert_eq!(api.music_reads, [true, false]);
        assert_eq!(stored(cfg.dir, MUSIC_CHECKPOINT), [A, C]);
        assert!(!cfg.dir.join(JOURNAL).exists());
        assert!(cfg.dir.join(COMPLETED).exists());
    }

    #[test]
    fn ambiguous_unlike_still_restores_like_and_keeps_journal() {
        let dir = tempdir().unwrap();
        let mut cfg = cfg(dir.path());
        cfg.bridge = true;
        seed(cfg.dir, LM_CHECKPOINT, &[C]);
        seed(cfg.dir, MUSIC_CHECKPOINT, &[C]);
        let mut api = Mock {
            ambiguous_unlike: true,
            ..Mock::default()
        };
        api.list("LM", &[C]);
        api.list("LL", &[A, C]);
        api.music.insert(A.into());
        assert!(run(&mut api, &cfg).is_err());
        assert!(api.music_liked.contains(A));
        assert!(cfg.dir.join(JOURNAL).exists());
        assert_eq!(stored(cfg.dir, MUSIC_CHECKPOINT), [C]);
    }

    #[test]
    fn journal_with_an_unrelated_pending_id_is_rejected() {
        let dir = tempdir().unwrap();
        let mut cfg = cfg(dir.path());
        cfg.bridge = true;
        let mut api = Mock::default();
        save_json(&cfg.dir.join(JOURNAL),&serde_json::json!({"recent_liked_ids":[A,C],"items":[{"videoId":B,"phase":"pending"}]})).unwrap();
        assert!(run(&mut api, &cfg).is_err());
        assert!(api.rated.is_empty() && api.reads.is_empty());
    }
    #[test]
    fn malformed_journal_cannot_trigger_writes() {
        let dir = tempdir().unwrap();
        let mut cfg = cfg(dir.path());
        cfg.bridge = true;
        let mut api = Mock::default();
        let path = cfg.dir.join(JOURNAL);
        for id in ["invalid", A] {
            fs::write(
                &path,
                serde_json::to_vec(&serde_json::json!({
                    "recent_liked_ids": [C],
                    "items": [
                        {"videoId": id, "phase": "restore_like"},
                        {"videoId": A, "phase": "restore_like"}
                    ]
                }))
                .unwrap(),
            )
            .unwrap();
            assert!(run(&mut api, &cfg).is_err());
        }
        assert!(api.rated.is_empty() && api.reads.is_empty());
    }
}
