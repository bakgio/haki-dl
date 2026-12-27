//! Resolve explicitly named inputs, ordinary media directories and recording tracks.
use super::{Error, Path, PathBuf, Result};
use regex::Regex;
use std::collections::BTreeMap;

pub(super) fn extension(path: &Path) -> String {
    path.extension()
        .and_then(|v| v.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}
fn name(path: &Path) -> String {
    path.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase()
}

fn natural_order(inputs: &mut [PathBuf]) {
    inputs.sort_by_cached_key(|p| {
        let name = p
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_ascii_lowercase();
        let init =
            name.starts_with("init.") || name.contains("_init.") || name.starts_with("init-");
        let mut parts = Vec::new();
        let mut remaining = name.as_str();
        while let Some(c) = remaining.as_bytes().first() {
            let numeric = c.is_ascii_digit();
            let end = remaining
                .bytes()
                .position(|v| v.is_ascii_digit() != numeric)
                .unwrap_or(remaining.len());
            let (piece, tail) = remaining.split_at(end);
            let value = if numeric {
                piece.trim_start_matches('0')
            } else {
                piece
            };
            parts.push((usize::from(numeric) * value.len(), value.to_string()));
            remaining = tail;
        }
        (!init, parts, name, p.clone())
    });
}

fn media(file: &Path, mux: bool) -> bool {
    let ext = extension(file);
    !name(file).starts_with(".re-")
        && (matches!(
            ext.as_str(),
            "ts" | "m2ts"
                | "mts"
                | "mp4"
                | "m4a"
                | "mkv"
                | "mov"
                | "webm"
                | "avi"
                | "aac"
                | "mp3"
                | "flac"
                | "wav"
                | "ogg"
                | "opus"
                | "ac3"
                | "eac3"
                | "h264"
                | "h265"
                | "hevc"
        ) || (mux && matches!(ext.as_str(), "srt" | "vtt" | "ass" | "ssa" | "sup")))
}

fn track_name(dir: &Path) -> bool {
    name(dir)
        .split_once('_')
        .is_some_and(|(first, _)| first.parse::<u32>().is_ok())
}

#[derive(Default)]
struct Listing {
    files: Vec<PathBuf>,
    tracks: Vec<PathBuf>,
    parts: Option<PathBuf>,
}

async fn list(dir: &Path) -> Result<Listing> {
    let mut listing = Listing::default();
    let mut entries = tokio::fs::read_dir(dir).await?;
    while let Some(entry) = entries.next_entry().await? {
        let kind = entry.file_type().await?;
        let path = entry.path();
        if kind.is_file() {
            listing.files.push(path)
        } else if kind.is_dir() {
            if name(&path) == "parts" {
                listing.parts = Some(path)
            } else if track_name(&path) {
                listing.tracks.push(path)
            }
        }
    }
    natural_order(&mut listing.tracks);
    natural_order(&mut listing.files);
    Ok(listing)
}

async fn single_part(dir: &Path) -> Result<Vec<PathBuf>> {
    let invalid = || Error::config("recording needs one part with a single track");
    let mut parts = tokio::fs::read_dir(dir).await?;
    let mut part = None;
    while let Some(entry) = parts.next_entry().await? {
        if entry.file_type().await?.is_dir()
            && name(&entry.path()).bytes().all(|c| c.is_ascii_digit())
        {
            if part.is_some() {
                return Err(invalid());
            }
            part = Some(entry.path());
        }
    }
    let mut listing = list(&part.ok_or_else(invalid)?).await?;
    if let [path] = listing.tracks.as_slice() {
        listing = list(path).await?;
    }
    if !listing.tracks.is_empty() || listing.parts.is_some() {
        return Err(invalid());
    }
    Ok(listing.files)
}

struct Recording {
    segment: Regex,
    init: Regex,
    fixed: Regex,
}

impl Recording {
    fn new() -> Result<Self> {
        let regex = |s| Regex::new(s).map_err(|_| Error::config("invalid recording expression"));
        Ok(Self {
            segment: regex(
                r"^(?:\d+(?:_\d+)?|\d{10,}_.+)(?:_dec)?\.(?:m4s|mp4|ts|aac|m4a|vtt|ttml)$",
            )?,
            init: regex(r"^_init(?:_\d+)?(?:_dec)?\.mp4$")?,
            fixed: regex(r"^\d+\.fix\.(?:srt|vtt)$")?,
        })
    }

    fn track(
        &self,
        files: &[PathBuf],
        explicit: bool,
        concat: bool,
    ) -> Result<Option<Vec<PathBuf>>> {
        let mut groups = BTreeMap::<String, [Option<PathBuf>; 2]>::new();
        let mut init = [None, None];
        let mut fixed = None;
        let mut standalone = false;
        let mut recording = explicit;
        for path in files {
            let file = name(path);
            let variant = usize::from(file.contains("_dec."));
            if self.fixed.is_match(&file) {
                if fixed.replace(path.clone()).is_some() {
                    return Err(Error::config("ambiguous fixed subtitles"));
                }
            } else if self.init.is_match(&file) {
                if !matches!(file.as_str(), "_init.mp4" | "_init_dec.mp4") {
                    return Err(Error::config(
                        "recording has multiple initialization sections",
                    ));
                }
                init[variant] = Some(path.clone());
                recording = true;
            } else if self.segment.is_match(&file) {
                let ext = extension(path);
                standalone |= matches!(ext.as_str(), "mp4" | "m4a");
                recording |= matches!(ext.as_str(), "m4s" | "ttml") || file.contains('_');
                groups.entry(file.replace("_dec.", ".")).or_default()[variant] = Some(path.clone());
            }
        }
        if let Some(path) = fixed {
            return Ok(Some(vec![path]));
        }
        if groups.is_empty() || (standalone && !recording) {
            return Ok(None);
        }
        let mut extensions = groups.keys().map(|k| extension(Path::new(k)));
        let ext = extensions.next().unwrap_or_default();
        if extensions.any(|e| e != ext) {
            return Err(Error::config(
                "mixed segment formats in one recording track",
            ));
        }
        let fragments = ext == "m4s";
        let ready =
            groups.values().all(|pair| pair[1].is_some()) && (!fragments || init[1].is_some());
        if !concat && !ready && groups.values().any(|pair| pair[1].is_some()) {
            return Err(Error::config("incomplete set of processed segments"));
        }
        let variant = usize::from(ready);
        let mut paths = groups
            .into_values()
            .map(|mut pair| {
                pair[variant]
                    .take()
                    .ok_or_else(|| Error::config("incomplete recording track"))
            })
            .collect::<Result<Vec<_>>>()?;
        natural_order(&mut paths);
        if fragments {
            paths.insert(
                0,
                init[variant]
                    .take()
                    .ok_or_else(|| Error::config("missing matching initialization file"))?,
            );
        }
        Ok(Some(paths))
    }
}

pub(super) struct Group {
    pub(super) paths: Vec<PathBuf>,
    owner: usize,
    pub(super) track: Option<super::recording::Track>,
}

#[derive(Default)]
pub(super) struct Plan {
    pub(super) groups: Vec<Group>,
    pub(super) servers: BTreeMap<usize, crate::concat::Input>,
    pub(super) protected: Vec<PathBuf>,
    pub(super) sources: Vec<PathBuf>,
    pub(super) demux: bool,
    pub(super) recording: bool,
}

impl Plan {
    fn push(&mut self, group: Vec<PathBuf>, owner: usize, track: Option<super::recording::Track>) {
        if !group.first().is_some_and(|p| name(p).starts_with("_init")) {
            self.demux |= group.iter().any(|p| {
                matches!(
                    extension(p).as_str(),
                    "mp4"
                        | "m4a"
                        | "mkv"
                        | "mov"
                        | "webm"
                        | "avi"
                        | "wav"
                        | "flac"
                        | "ogg"
                        | "opus"
                )
            });
        }
        self.groups.push(Group {
            paths: group,
            owner,
            track,
        });
    }

    pub(super) fn imports(
        &self,
        metadata: &BTreeMap<usize, crate::mux::MuxImport>,
    ) -> Vec<Option<crate::mux::MuxImport>> {
        self.groups
            .iter()
            .map(|group| {
                let mut import = metadata.get(&group.owner).cloned();
                if let Some(language) = group.track.as_ref().and_then(|t| t.language.as_ref()) {
                    let info =
                        import.get_or_insert_with(|| crate::mux::MuxImport::new(&group.paths[0]));
                    info.language.get_or_insert_with(|| language.clone());
                }
                import
            })
            .collect()
    }

    async fn recording(
        &mut self,
        listing: Listing,
        explicit: bool,
        rules: &Recording,
        owner: usize,
        op: &str,
    ) -> Result<bool> {
        let part = listing.parts.is_some();
        let files = if let Some(parts) = listing.parts {
            // Protect the whole source track, including its initialization
            // cache and files outside the selected nested part.
            if let Some(root) = parts.parent() {
                self.protected.push(tokio::fs::canonicalize(root).await?);
            }
            single_part(&parts).await?
        } else {
            listing.files
        };
        if let Some(paths) = rules.track(&files, explicit || part, op == "concat")? {
            self.recording = true;
            self.sources.extend(files);
            let track = if op == "mux"
                || (op == "merge" && paths.last().is_some_and(|p| extension(p) == "m4s"))
            {
                let info = super::recording::Track::inspect(&paths).await?;
                (op == "mux").then_some(info)
            } else {
                None
            };
            self.push(paths, owner, track);
            return Ok(true);
        }
        if part {
            return Err(Error::config("empty recording part"));
        }
        Ok(false)
    }

    pub(super) async fn resolve(
        files: Vec<PathBuf>,
        op: &str,
        pattern: Option<&str>,
    ) -> Result<Self> {
        let pattern = pattern
            .map(|s| {
                if s.trim().is_empty() || s.contains(['/', '\\']) {
                    return Err(Error::config("expected a file name pattern"));
                }
                Regex::new(&format!(
                    "(?i)^{}$",
                    regex::escape(s).replace("\\*", ".*").replace("\\?", ".")
                ))
                .map_err(|_| Error::config("invalid pattern"))
            })
            .transpose()?;
        let rules = Recording::new()?;
        let mut plan = Self::default();
        let mut directory = false;
        for (owner, path) in files.into_iter().enumerate() {
            if !tokio::fs::metadata(&path).await?.is_dir() {
                plan.sources.push(path.clone());
                plan.push(vec![path], owner, None);
                continue;
            }
            directory = true;
            let mut listing = list(&path).await?;
            let start = plan.groups.len();
            if pattern.is_none() {
                for track in &listing.tracks {
                    plan.recording(list(track).await?, true, &rules, owner, op)
                        .await?;
                }
                if plan.groups.len() > start {
                    if op != "mux" && plan.groups.len() > start + 1 {
                        return Err(Error::config(
                            "multiple tracks require mux or an explicit track directory",
                        ));
                    }
                    continue;
                }
                let candidate = Listing {
                    files: listing.files.clone(),
                    parts: listing.parts.take(),
                    ..Default::default()
                };
                if plan
                    .recording(candidate, track_name(&path), &rules, owner, op)
                    .await?
                {
                    continue;
                }
            }
            for file in listing.files {
                let base = name(&file);
                if pattern.as_ref().map_or_else(
                    || !rules.init.is_match(&base) && media(&file, op == "mux"),
                    |p| p.is_match(&base),
                ) {
                    plan.sources.push(file.clone());
                    plan.push(vec![file], owner, None)
                }
            }
            if plan.groups.len() == start {
                return Err(Error::config("no matching files in input directory"));
            }
        }
        if pattern.is_some() && !directory {
            return Err(Error::config("--pattern needs a directory input"));
        }
        Ok(plan)
    }

    pub(super) async fn input(&self, index: usize, path: &Path) -> Result<PathBuf> {
        if let Some(server) = self.servers.get(&index) {
            Ok(PathBuf::from(&server.url))
        } else {
            Ok(tokio::fs::canonicalize(path).await?)
        }
    }

    pub(super) async fn materialize(
        &mut self,
        dir: &Path,
        mux: bool,
        demux: bool,
        mkvmerge: bool,
    ) -> Result<Vec<PathBuf>> {
        let mut paths = Vec::new();
        let tracks = dir.join("tracks");
        for (i, mut group) in std::mem::take(&mut self.groups).into_iter().enumerate() {
            let files = &group.paths;
            let initialized = files.first().is_some_and(|p| name(p).starts_with("_init"));
            if let Some(track) = group.track.as_mut().filter(|t| t.is_caption()) {
                tokio::fs::create_dir_all(&tracks).await?;
                let Some(path) = track
                    .captions(files, tracks.join(format!("{i}.srt")))
                    .await?
                else {
                    eprintln!("Skipping empty recorded subtitle track {i}.");
                    continue;
                };
                paths.push(path);
            } else if !mkvmerge && (mux || (demux && initialized)) && files.len() > 1 {
                self.servers
                    .insert(paths.len(), crate::concat::Input::serve(files).await?);
                // Keep the path for format detection. Only generated URLs
                // can replace a local path when constructing tool arguments.
                paths.push(files[0].clone());
            } else if mux && files.len() > 1 {
                tokio::fs::create_dir_all(&tracks).await?;
                let path = tracks.join(format!("{i}.{}", extension(&files[0])));
                crate::combine_files(files, &path).await?;
                paths.push(path)
            } else {
                paths.extend(files.iter().cloned())
            }
            self.groups.push(group);
        }
        if paths.is_empty() {
            return Err(Error::config("recording has no usable tracks"));
        }
        Ok(paths)
    }
}
