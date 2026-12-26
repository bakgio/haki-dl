//! Local file utilities. Work on a private staging file and install only on success.
use crate::session::{find_runtime_tool, write_ffmpeg_concat_list};
use crate::{Error, FfmpegConcatMode, Result};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

pub(super) fn is_command(name: &str) -> bool {
    matches!(name, "doctor" | "concat" | "merge" | "mux")
}

pub(super) async fn dispatch(tokens: &[String]) -> Option<Result<()>> {
    let (name, args) = tokens.split_first()?;
    if !is_command(name) {
        return None;
    }
    if args
        .iter()
        .any(|a| matches!(a.as_str(), "-?" | "-h" | "--help"))
    {
        if name == "doctor" {
            println!(
                "haki-dl doctor [--json] [--tool-timeout SEC] [--ffmpeg-binary-path PATH] [--mkvmerge-binary-path PATH] [--decryption-engine ENGINE] [--decryption-binary-path PATH]"
            );
        } else {
            println!(
                "haki-dl {name} -i FILE [-i FILE ...] -o OUTPUT [--input-dir DIR --pattern GLOB] [--dry-run] [--overwrite]"
            );
            if name == "merge" {
                println!("Choose --ffmpeg-concat-mode LOCAL_HTTP, PROTOCOL or DEMUXER");
            }
            if name == "mux" {
                println!(
                    "Add a track with -i path=FILE:lang=CODE:name=TITLE. Use --auto-subtitle-fix false to disable MP4 subtitle conversion."
                );
                println!(
                    "Choose --muxer ffmpeg or mkvmerge and optionally --title TITLE and --mux-import OPTIONS"
                );
            }
        }
        println!("Use --config FILE or --no-config to control saved defaults.");
        return Some(Ok(()));
    }
    let args = match common_options(args) {
        Ok(a) => a,
        Err(e) => return Some(Err(e)),
    };
    Some(if name == "doctor" {
        doctor(&args).await
    } else {
        process(name, &args).await
    })
}

fn common_options(tokens: &[String]) -> Result<Vec<String>> {
    let mut args = Vec::new();
    let mut rest = tokens.iter().peekable();
    while let Some(arg) = rest.next() {
        let (key, value) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(k, v)| (k, Some(v)));
        match key {
            "--ui-language" => {
                super::parse_ui_language(
                    value
                        .or_else(|| rest.next().map(String::as_str))
                        .ok_or_else(|| Error::config("missing UI language"))?,
                )?;
            }
            "--force-ansi-console" | "--no-ansi-color" => {
                if let Some(v) = value {
                    super::parse_bool(v)?;
                } else if rest.peek().is_some_and(|s| super::is_bool_text(s)) {
                    rest.next();
                }
            }
            _ if key.starts_with('-') && value.is_some() => {
                args.push(key.to_owned());
                args.push(value.unwrap_or_default().to_owned());
            }
            _ => args.push(arg.clone()),
        }
    }
    Ok(args)
}

fn next(args: &mut std::slice::Iter<'_, String>) -> Result<String> {
    args.next()
        .cloned()
        .ok_or_else(|| Error::config("missing tool option value"))
}

async fn doctor(args: &[String]) -> Result<()> {
    let mut args = args.iter();
    let mut json = false;
    let mut timeout = 5u64;
    let mut engine = crate::DecryptionEngine::Mp4decrypt;
    let mut decrypt_binary = None;
    let mut binaries = [
        ("ffmpeg", None),
        ("mkvmerge", None),
        ("mp4decrypt", None),
        ("shaka-packager", None),
    ];
    while let Some(opt) = args.next() {
        match opt.as_str() {
            "--json" => json = true,
            "--decryption-engine" => engine = super::parse_decryption_engine(&next(&mut args)?)?,
            "--decryption-binary-path" => decrypt_binary = Some(PathBuf::from(next(&mut args)?)),
            "--tool-timeout" => {
                timeout = next(&mut args)?
                    .parse()
                    .ok()
                    .filter(|v| *v > 0)
                    .ok_or_else(|| Error::config("expected positive seconds"))?
            }
            "--ffmpeg-binary-path" => binaries[0].1 = Some(PathBuf::from(next(&mut args)?)),
            "--mkvmerge-binary-path" => binaries[1].1 = Some(PathBuf::from(next(&mut args)?)),
            _ => return Err(Error::config("unknown doctor option")),
        }
    }
    if let Some(path) = decrypt_binary {
        let index = match engine {
            crate::DecryptionEngine::Ffmpeg => 0,
            crate::DecryptionEngine::Mp4decrypt => 2,
            crate::DecryptionEngine::ShakaPackager => 3,
            crate::DecryptionEngine::Mp4forge => {
                return Err(Error::config("mp4forge does not use a binary path"));
            }
        };
        binaries[index].1 = Some(path);
    }
    let mut results = vec![("mp4forge", cfg!(feature = "mp4forge"))];
    for (name, path) in binaries {
        let aliases = if name == "shaka-packager" {
            vec![name, "shaka_packager", "packager"]
        } else {
            vec![name]
        };
        let path = match path {
            Some(p) => Some(p),
            None => find_runtime_tool(&aliases).await,
        };
        let available = if let Some(path) = path {
            let mut probe = Command::new(path);
            probe
                .kill_on_drop(true)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .arg(match name {
                    "ffmpeg" => "-version",
                    "mp4decrypt" => "--help",
                    _ => "--version",
                });
            matches!(tokio::time::timeout(Duration::from_secs(timeout),probe.status()).await,Ok(Ok(status)) if status.success() || (name=="mp4decrypt" && status.code()==Some(1)))
        } else {
            false
        };
        results.push((name, available));
    }
    if json {
        let fields = results
            .iter()
            .map(|(name, ok)| format!("\"{name}\":{ok}"))
            .collect::<Vec<_>>();
        println!("{{{}}}", fields.join(","));
    } else {
        for (name, ok) in results {
            println!("{name}  {}", if ok { "available" } else { "unavailable" });
        }
    }
    Ok(())
}

async fn directory(dir: &Path, pattern: Option<&str>) -> Result<Vec<PathBuf>> {
    let regex = pattern
        .map(|s| {
            regex::Regex::new(&format!(
                "^{}$",
                regex::escape(s).replace("\\*", ".*").replace("\\?", ".")
            ))
        })
        .transpose()
        .map_err(|_| Error::config("invalid input pattern"))?;
    let mut inputs = Vec::new();
    let mut entries = tokio::fs::read_dir(dir).await?;
    while let Some(entry) = entries.next_entry().await? {
        if !entry.file_type().await?.is_file() {
            continue;
        }
        let path = entry.path();
        let name = entry.file_name();
        let extension = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if regex.as_ref().map_or(
            {
                matches!(
                    extension.as_str(),
                    "ts" | "m4s" | "mp4" | "m4a" | "mov" | "mkv" | "srt" | "vtt" | "aac" | "webm"
                )
            },
            |r| r.is_match(&name.to_string_lossy()),
        ) {
            inputs.push(path);
        }
    }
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
    if inputs.is_empty() {
        return Err(Error::config("no matching files in input directory"));
    }
    Ok(inputs)
}

async fn process(name: &str, args: &[String]) -> Result<()> {
    let mut args = args.iter();
    let mut files = Vec::new();
    let mut imports = Vec::new();
    let mut output = None;
    let mut mode = None;
    let mut dry = false;
    let mut overwrite = false;
    let mut ffmpeg = None;
    let mut mkvmerge = None;
    let mut muxer = "ffmpeg".to_owned();
    let mut title = None;
    let mut dir = None;
    let mut pattern = None;
    let mut fix_subtitles = true;
    while let Some(opt) = args.next() {
        match opt.as_str() {
            "-i" | "--input" => {
                let input = next(&mut args)?;
                if name == "mux" && input.starts_with("path=") {
                    imports.push(super::parse_mux_import(&input).await?);
                } else {
                    files.push(PathBuf::from(input));
                }
            }
            "--auto-subtitle-fix" if name == "mux" => {
                let value = args.as_slice().first().filter(|v| super::is_bool_text(v));
                fix_subtitles = if value.is_some() {
                    super::parse_bool(&next(&mut args)?)?
                } else {
                    true
                };
            }
            "-o" | "--output" if output.is_none() => output = Some(PathBuf::from(next(&mut args)?)),
            "--input-dir" => dir = Some(PathBuf::from(next(&mut args)?)),
            "--pattern" => pattern = Some(next(&mut args)?),
            "--overwrite" => overwrite = true,
            "--dry-run" => dry = true,
            "--ffmpeg-binary-path" if name != "concat" => {
                ffmpeg = Some(PathBuf::from(next(&mut args)?))
            }
            "--ffmpeg-concat-mode" if name == "merge" => {
                mode = Some(next(&mut args)?.parse::<FfmpegConcatMode>()?)
            }
            "--mkvmerge-binary-path" if name == "mux" => {
                mkvmerge = Some(PathBuf::from(next(&mut args)?))
            }
            "--muxer" if name == "mux" => muxer = next(&mut args)?.to_ascii_lowercase(),
            "--title" if name == "mux" => title = Some(next(&mut args)?),
            "--mux-import" if name == "mux" => {
                imports.push(super::parse_mux_import(&next(&mut args)?).await?)
            }
            _ => return Err(Error::config("unexpected file tool option, see --help")),
        }
    }
    if let Some(dir) = dir {
        if !files.is_empty() {
            return Err(Error::config("choose -i or --input-dir"));
        }
        files = directory(&dir, pattern.as_deref()).await?;
    } else if pattern.is_some() {
        return Err(Error::config("--pattern needs --input-dir"));
    }
    if files.is_empty() && imports.is_empty() {
        return Err(Error::config("at least one input is required"));
    }
    let out = output.ok_or_else(|| Error::config("missing -o output"))?;
    if !matches!(muxer.as_str(), "ffmpeg" | "mkvmerge") {
        return Err(Error::config("unknown local muxer"));
    }
    if muxer == "mkvmerge"
        && !out
            .extension()
            .is_some_and(|s| s.eq_ignore_ascii_case("mkv"))
    {
        return Err(Error::config("mkvmerge requires MKV output"));
    }
    let existing = if tokio::fs::try_exists(&out).await? {
        if !overwrite || !out.is_file() {
            return Err(Error::config("output already exists"));
        }
        Some(tokio::fs::canonicalize(&out).await?)
    } else {
        None
    };
    let mut paths = Vec::new();
    for file in files {
        if file.is_dir() {
            paths.extend(directory(&file, None).await?);
        } else {
            paths.push(file);
        }
    }
    for p in paths.iter().chain(imports.iter().map(|i| &i.path)) {
        if !tokio::fs::metadata(p).await?.is_file() {
            return Err(Error::config("expected a regular file"));
        }
        if existing.is_some() && Some(tokio::fs::canonicalize(p).await?) == existing {
            return Err(Error::config("output overlaps an input"));
        }
    }
    if dry {
        println!(
            "{name} {} inputs -> {}",
            paths.len() + imports.len(),
            out.display()
        );
        return Ok(());
    }
    let parent = out
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    tokio::fs::create_dir_all(parent).await?;
    let temp = tempfile::tempdir_in(parent)?;
    let target = temp.path().join(
        out.file_name()
            .ok_or_else(|| Error::config("output file name required"))?,
    );
    if name == "concat" {
        crate::combine_files(&paths, &target).await?;
    } else {
        let mkv = muxer == "mkvmerge";
        let program = if mkv { mkvmerge } else { ffmpeg }.unwrap_or_else(|| PathBuf::from(&muxer));
        let mut cmd = Command::new(program);
        cmd.kill_on_drop(true).stdin(Stdio::null());
        let mut server = None;
        if mkv {
            cmd.arg("-o").arg(&target);
        } else {
            cmd.args(["-nostdin", "-loglevel", "error"]);
        }
        if name == "merge" {
            let strategy = mode.unwrap_or_else(|| {
                if paths.len() > 1
                    && paths.iter().all(|p| {
                        p.extension().is_some_and(|e| {
                            e.eq_ignore_ascii_case("mp4") || e.eq_ignore_ascii_case("mkv")
                        })
                    })
                {
                    FfmpegConcatMode::Demuxer
                } else {
                    FfmpegConcatMode::LocalHttp
                }
            });
            match strategy {
                FfmpegConcatMode::LocalHttp => {
                    let input = crate::concat::Input::serve(&paths).await?;
                    cmd.args(["-i", &input.url]);
                    server = Some(input);
                }
                FfmpegConcatMode::Demuxer => {
                    let list = temp.path().join("files.txt");
                    write_ffmpeg_concat_list(&paths, &list).await?;
                    cmd.args(["-f", "concat", "-safe", "0", "-i"]).arg(list);
                }
                FfmpegConcatMode::Protocol => {
                    let names = paths
                        .iter()
                        .map(|p| p.to_string_lossy())
                        .collect::<Vec<_>>();
                    if names.iter().any(|s| s.contains('|')) {
                        return Err(Error::config("invalid concat protocol path"));
                    }
                    cmd.arg("-i").arg(format!("concat:{}", names.join("|")));
                }
            }
            cmd.args(["-map", "0"]);
        } else {
            for path in &paths {
                if !mkv {
                    cmd.arg("-i");
                }
                cmd.arg(tokio::fs::canonicalize(path).await?);
            }
            for import in &imports {
                if mkv {
                    if let Some(lang) = &import.language {
                        cmd.arg("--language").arg(format!("0:{lang}"));
                    }
                    if let Some(label) = &import.name {
                        cmd.arg("--track-name").arg(format!("0:{label}"));
                    }
                } else {
                    cmd.arg("-i");
                }
                cmd.arg(tokio::fs::canonicalize(&import.path).await?);
            }
            if !mkv {
                for i in 0..paths.len() + imports.len() {
                    cmd.arg("-map").arg(i.to_string());
                }
                for (i, import) in imports.iter().enumerate() {
                    if let Some(lang) = &import.language {
                        cmd.arg(format!("-metadata:s:{}", paths.len() + i))
                            .arg(format!("language={lang}"));
                    }
                    if let Some(label) = &import.name {
                        cmd.arg(format!("-metadata:s:{}", paths.len() + i))
                            .arg(format!("title={label}"));
                    }
                }
            }
            if let Some(t) = title {
                if mkv {
                    cmd.arg("--title").arg(t);
                } else {
                    cmd.arg("-metadata").arg(format!("title={t}"));
                }
            }
        }
        if !mkv {
            cmd.args(["-c", "copy"]);
            if name == "mux"
                && fix_subtitles
                && target
                    .extension()
                    .is_some_and(|s| s.eq_ignore_ascii_case("mp4"))
            {
                cmd.args(["-c:s", "mov_text"]);
            }
            cmd.arg(&target);
        }
        let status = cmd.status().await?;
        drop(server);
        if !status.success() {
            return Err(Error::mux("local media process failed"));
        }
    }
    if overwrite {
        tokio::fs::rename(&target, &out).await?;
    } else {
        tokio::fs::hard_link(&target, &out).await?;
    }
    Ok(())
}
