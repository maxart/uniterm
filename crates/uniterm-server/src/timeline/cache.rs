//! Bounded UTC pointer caches and streaming fallback for one local day.
use super::*;
use std::collections::BTreeMap;
use std::ops::RangeInclusive;

/// The filter text of one pointer, shared by the streaming and cached scans.
pub(super) fn haystack(context: &TimelineContext, provider: &str, session: Option<&str>) -> String {
    format!(
        "{} {} {} {} {}",
        context.project_name,
        context.root,
        context.branch,
        provider,
        session.unwrap_or("")
    )
    .to_lowercase()
}

/// Rows kept in memory across all cached buckets. Larger days stream.
const CACHED_ROWS: usize = 262_144;
/// Distinct context, provider and session combinations kept per bucket.
const CACHED_LABELS: usize = 16_384;
/// A local day touches at most three UTC buckets; keep one day and a spare.
const CACHED_BUCKETS: usize = 4;

/// One pointer without its repeated strings.
#[derive(Clone, Copy)]
struct CachedRow {
    sequence: u64,
    timestamp_ms: u64,
    offset: u64,
    bytes: u64,
    label: u32,
}

/// Pointer rows of one day bucket, parsed once. Bucket files only grow, so a
/// later query reads the bytes appended since and nothing else.
#[derive(Default)]
pub(super) struct BucketCache {
    bucket: u64,
    /// Bytes of the pointer file already parsed into `rows`.
    consumed: u64,
    /// Stream until another local day or eviction frees more room.
    overflow_at: Option<usize>,
    rows: Vec<CachedRow>,
    labels: Vec<(TimelineContext, String)>,
    interned: HashMap<String, u32>,
    label_bytes: usize,
    summary: ProjectSummary,
}

/// Independent of paging and filtering. Advance across new pointers once, while
/// retaining the first-seen Project order and its latest context at this cursor.
#[derive(Default)]
struct ProjectSummary {
    bounds: (u64, u64),
    end: usize,
    order: Vec<u64>,
    labels: HashMap<u64, u32>,
}

/// Both the cached prefix and any streamed rows must be complete and
/// strictly increasing. Otherwise a duplicate can silently hide evidence.
fn read_pointer(
    reader: &mut impl BufRead,
    line: &mut String,
    bucket: u64,
    previous: &mut Option<u64>,
    work: &mut Work,
) -> std::io::Result<Option<RowPointer>> {
    line.clear();
    let read = reader.read_line(line)?;
    if read == 0 {
        return Ok(None);
    }
    if !line.ends_with('\n') {
        return Err(std::io::Error::other("Truncated timeline row index"));
    }
    let pointer: RowPointer =
        serde_json::from_str(&crate::privacy::decode_line(line)?).map_err(std::io::Error::other)?;
    work.pointer_bytes += read as u64;
    work.pointer_rows += 1;
    if previous.is_some_and(|seq| seq >= pointer.sequence)
        || pointer.timestamp_ms / DAY_MS != bucket
    {
        return Err(std::io::Error::other(
            "Timeline row index out of order or in wrong bucket",
        ));
    }
    *previous = Some(pointer.sequence);
    Ok(Some(pointer))
}

impl BucketCache {
    fn extend(
        &mut self,
        file: &mut std::fs::File,
        budget: usize,
        work: &mut Work,
    ) -> std::io::Result<bool> {
        let mut reader = std::io::BufReader::new(file);
        reader.seek(std::io::SeekFrom::Start(self.consumed))?;
        let mut line = String::new();
        let mut previous = self.rows.last().map(|row| row.sequence);
        while let Some(pointer) =
            read_pointer(&mut reader, &mut line, self.bucket, &mut previous, work)?
        {
            if self.rows.len() >= budget {
                return Ok(false);
            }
            let key = format!(
                "{}\u{0}{}\u{0}{}",
                serde_json::to_string(&pointer.context).map_err(std::io::Error::other)?,
                pointer.provider,
                pointer.session_id.as_deref().unwrap_or("")
            );
            let label = match self.interned.get(&key) {
                Some(label) => *label,
                None => {
                    if self.labels.len() >= CACHED_LABELS {
                        return Ok(false);
                    }
                    let label = self.labels.len() as u32;
                    let text = haystack(
                        &pointer.context,
                        &pointer.provider,
                        pointer.session_id.as_deref(),
                    );
                    // Context, the search string and the intern key all own data.
                    // Bound their size as well as their count for long paths.
                    self.label_bytes += key.len() * 2 + text.len();
                    if self.label_bytes > 1024 * 1024 {
                        return Ok(false);
                    }
                    self.labels.push((pointer.context, text));
                    self.interned.insert(key, label);
                    label
                }
            };
            self.rows.push(CachedRow {
                sequence: pointer.sequence,
                timestamp_ms: pointer.timestamp_ms,
                offset: pointer.offset,
                bytes: pointer.bytes,
                label,
            });
            self.consumed += line.len() as u64;
        }
        Ok(true)
    }
}

impl Index {
    /// Siblings needed by this same local day must survive every pass. Evict
    /// unrelated history first, then remember the budget at which this bucket
    /// failed so warm reads do not probe it again before streaming.
    fn cached_bucket(
        &mut self,
        bucket: u64,
        siblings: &RangeInclusive<u64>,
        file: &mut std::fs::File,
    ) -> std::io::Result<Option<&mut BucketCache>> {
        let length = file.metadata()?.len();
        let fresh = || BucketCache {
            bucket,
            ..Default::default()
        };
        let mut cache = match self.days.iter().position(|c| c.bucket == bucket) {
            Some(i) => self.days.remove(i),
            None => fresh(),
        };
        let cap = self.row_cap.unwrap_or(CACHED_ROWS);
        let pinned: usize = self
            .days
            .iter()
            .filter(|c| siblings.contains(&c.bucket))
            .map(|c| c.rows.len())
            .sum();
        let budget = cap.saturating_sub(pinned);
        if cache.consumed > length || cache.overflow_at.is_some_and(|limit| budget > limit) {
            cache = fresh();
        }
        if cache.overflow_at.is_none() && cache.consumed < length {
            let held: usize = self.days.iter().map(|c| c.rows.len()).sum();
            let mut kept = cache.extend(file, cap.saturating_sub(held), &mut self.work)?;
            if !kept && held > pinned {
                self.days.retain(|c| siblings.contains(&c.bucket));
                kept = cache.extend(file, budget, &mut self.work)?;
            }
            if !kept {
                cache = fresh();
                cache.overflow_at = Some(budget);
                cache.consumed = length;
            }
        }
        if self.days.len() >= CACHED_BUCKETS {
            if let Some(i) = self.days.iter().position(|c| !siblings.contains(&c.bucket)) {
                self.days.remove(i);
            } else {
                return Ok(None);
            }
        }
        self.days.push(cache);
        Ok(self.days.last_mut().filter(|c| c.overflow_at.is_none()))
    }

    pub(super) fn read_page(
        &mut self,
        root: &std::path::Path,
        day: &mut TimelineDay,
        filter: &str,
        before: Option<u64>,
        through: u64,
    ) -> std::io::Result<Vec<TimelineEntry>> {
        let mut rows: BTreeMap<u64, CachedRow> = BTreeMap::new();
        let mut more = false;
        let mut projects = BTreeMap::new();
        let (start_ms, end_ms) = (day.start_ms, day.end_ms);
        let mut projects_truncated = false;
        let mut record_project = |context: TimelineContext| {
            if let Some(project) = context.project {
                if projects.len() < 256 || projects.contains_key(&project.0) {
                    projects.insert(project.0, context);
                } else {
                    projects_truncated = true;
                }
            }
        };
        let mut record_row = |row: CachedRow| {
            rows.insert(row.sequence, row);
            if rows.len() > PAGE_SIZE {
                rows.pop_first();
                more = true;
            }
        };
        let buckets = start_ms / DAY_MS..=end_ms.saturating_sub(1) / DAY_MS;
        for bucket in buckets.clone() {
            let path = root.join(format!("{bucket}.rows"));
            let mut file = match std::fs::File::open(&path) {
                Ok(file) => file,
                Err(e)
                    if e.kind() == std::io::ErrorKind::NotFound
                        && !root.join(format!("{bucket}.jsonl")).exists() =>
                {
                    continue
                }
                Err(e) => return Err(e),
            };
            if let Some(cache) = self.cached_bucket(bucket, &buckets, &mut file)? {
                let end = cache.rows.partition_point(|row| row.sequence <= through);
                if cache.summary.bounds != (start_ms, end_ms) || cache.summary.end > end {
                    cache.summary = ProjectSummary {
                        bounds: (start_ms, end_ms),
                        ..Default::default()
                    };
                }
                for row in &cache.rows[cache.summary.end..end] {
                    if (start_ms..end_ms).contains(&row.timestamp_ms) {
                        if let Some(project) = cache.labels[row.label as usize].0.project {
                            if cache.summary.labels.insert(project.0, row.label).is_none() {
                                cache.summary.order.push(project.0);
                            }
                        }
                    }
                }
                cache.summary.end = end;
                for project in &cache.summary.order {
                    record_project(
                        cache.labels[cache.summary.labels[project] as usize]
                            .0
                            .clone(),
                    );
                }
                let end = before.map_or(end, |b| {
                    cache.rows[..end].partition_point(|row| row.sequence < b)
                });
                // Evaluate a nonempty filter once per visited label, even on
                // a miss spanning hundreds of thousands of repeated rows.
                let mut matches = if filter.is_empty() {
                    Vec::new()
                } else {
                    vec![None; cache.labels.len()]
                };
                for row in cache.rows[..end]
                    .iter()
                    .rev()
                    .filter(|r| {
                        (start_ms..end_ms).contains(&r.timestamp_ms)
                            && (filter.is_empty()
                                || *matches[r.label as usize].get_or_insert_with(|| {
                                    cache.labels[r.label as usize].1.contains(filter)
                                }))
                    })
                    .take(PAGE_SIZE + 1)
                {
                    record_row(*row);
                }
                continue;
            }
            // A day too dense to keep in memory is streamed, as before.
            file.rewind()?;
            let mut reader = std::io::BufReader::new(file);
            let mut line = String::new();
            let mut previous = None;
            while let Some(pointer) = read_pointer(
                &mut reader,
                &mut line,
                bucket,
                &mut previous,
                &mut self.work,
            )? {
                if !(start_ms..end_ms).contains(&pointer.timestamp_ms) || pointer.sequence > through
                {
                    continue;
                }
                let selected = before.is_none_or(|b| pointer.sequence < b)
                    && (filter.is_empty()
                        || haystack(
                            &pointer.context,
                            &pointer.provider,
                            pointer.session_id.as_deref(),
                        )
                        .contains(filter));
                record_project(pointer.context);
                if selected {
                    record_row(CachedRow {
                        sequence: pointer.sequence,
                        timestamp_ms: pointer.timestamp_ms,
                        offset: pointer.offset,
                        bytes: pointer.bytes,
                        label: 0,
                    });
                }
            }
        }
        day.projects_truncated = projects_truncated;
        // Clock rollback can move sequence order across UTC buckets.
        let mut entries = Vec::with_capacity(rows.len());
        let mut files = HashMap::new();
        let mut bytes = Vec::new();
        for pointer in rows.into_values() {
            use std::collections::hash_map::Entry;
            use std::io::Read;
            let bucket = pointer.timestamp_ms / DAY_MS;
            let file = match files.entry(bucket) {
                Entry::Occupied(slot) => slot.into_mut(),
                Entry::Vacant(slot) => {
                    slot.insert(std::fs::File::open(root.join(format!("{bucket}.jsonl")))?)
                }
            };
            file.seek(std::io::SeekFrom::Start(pointer.offset))?;
            if pointer.bytes > 128 * 1024 {
                return Err(std::io::Error::other("Oversized timeline row"));
            }
            bytes.resize(pointer.bytes as usize, 0);
            file.read_exact(&mut bytes)?;
            let record = std::str::from_utf8(&bytes).map_err(std::io::Error::other)?;
            let entry: TimelineEntry = serde_json::from_str(&crate::privacy::decode_line(record)?)
                .map_err(std::io::Error::other)?;
            if entry.sequence != pointer.sequence || entry.timestamp_ms != pointer.timestamp_ms {
                return Err(std::io::Error::other("Timeline row index mismatch"));
            }
            entries.push(entry);
        }
        if more {
            day.next_before = entries.first().map(|e| e.sequence);
        }
        day.projects = projects.into_values().collect();
        Ok(entries)
    }
}
