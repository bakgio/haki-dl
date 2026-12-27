//! Local file utilities. Work on a private staging file and install only on success.
mod doctor;
mod inputs;
mod recording;
mod timeline;
use crate::session::write_ffmpeg_concat_list;
use crate::{Error, FfmpegConcatMode, Result};
use std::path::{Path, PathBuf};
use std::process::{ExitCode, Stdio};
use tokio::process::Command;

pub(super) fn is_command(name: &str) -> bool {
    matches!(name, "doctor" | "concat" | "merge" | "mux")
}

pub(super) async fn dispatch(tokens: &[String]) -> Option<Result<ExitCode>> {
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
                "haki-dl {name} -i FILE_OR_DIR [-i FILE_OR_DIR ...] -o OUTPUT [--pattern GLOB] [--dry-run] [--overwrite]"
            );
            println!(
                "Use --input and --output for -i and -o, or --input-dir DIR for one directory."
            );
            if name != "concat" {
                println!(
                    "Choose MP4, M4A, MKV or TS output. Override FFmpeg with --ffmpeg-binary-path PATH."
                );
            }
            if name == "merge" {
                println!("Choose --ffmpeg-concat-mode LOCAL_HTTP, PROTOCOL or DEMUXER");
            }
            if name == "mux" {
                println!(
                    "Add a track with -i path=FILE:lang=CODE:name=TITLE. Use --auto-subtitle-fix false to disable subtitle timing repair and MP4 conversion."
                );
                println!(
                    "Choose --muxer ffmpeg or mkvmerge and optionally --mkvmerge-binary-path PATH, --title TITLE and --mux-import OPTIONS"
                );
            }
        }
        println!("Use --config FILE or --no-config to control saved defaults.");
        println!(
            "Display options include --help, --ui-language LANG, --force-ansi-console and --no-ansi-color."
        );
        return Some(Ok(ExitCode::SUCCESS));
    }
    let args = match common_options(args) {
        Ok(a) => a,
        Err(e) => return Some(Err(e)),
    };
    Some(if name == "doctor" {
        doctor::run(&args).await
    } else {
        process(name, &args).await.map(|()| ExitCode::SUCCESS)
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

fn flag(args: &mut std::slice::Iter<'_, String>) -> Result<bool> {
    if args
        .as_slice()
        .first()
        .is_some_and(|s| super::is_bool_text(s))
    {
        super::parse_bool(&next(args)?)
    } else {
        Ok(true)
    }
}

// FFmpeg numbers output streams, so a single input can shift every subsequent index.
async fn map_tracks(
    cmd: &mut Command,
    program: &Path,
    paths: &[PathBuf],
    imports: &[Option<&crate::mux::MuxImport>],
    audio_only: bool,
) -> Result<()> {
    let mut index = 0;
    let metadata = imports.iter().any(Option::is_some);
    for (i, (path, &import)) in paths.iter().zip(imports).enumerate() {
        if !metadata {
            cmd.arg("-map").arg(if audio_only {
                format!("{i}:a?")
            } else {
                i.to_string()
            });
            continue;
        }
        let infos = crate::media_info::probe_ffmpeg_media_infos(
            program,
            &tokio::fs::canonicalize(path).await?,
        )
        .await?;
        let mut mapped = 0;
        for (kind, spec) in [("Video", "v"), ("Audio", "a"), ("Subtitle", "s")] {
            if audio_only && spec != "a" {
                continue;
            }
            let count = infos
                .iter()
                .filter(|v| v.media_type.as_deref() == Some(kind))
                .count();
            if count == 0 {
                continue;
            }
            cmd.arg("-map").arg(format!("{i}:{spec}"));
            for _ in 0..count {
                let key = format!("-metadata:s:{index}");
                if let Some(lang) = import.and_then(|v| v.language.as_ref()) {
                    cmd.arg(&key).arg(format!(
                        "language={}",
                        crate::mux::convert_language_code(lang)
                    ));
                }
                if let Some(label) = import.and_then(|v| v.name.as_ref()) {
                    cmd.arg(&key)
                        .arg(format!("title={label}"))
                        .arg(&key)
                        .arg(format!("handler_name={label}"));
                }
                index += 1;
                mapped += 1;
            }
        }
        if mapped == 0 && (!audio_only || import.is_some()) {
            return Err(Error::mux("input has no compatible media streams"));
        }
    }
    Ok(())
}

async fn process(name: &str, args: &[String]) -> Result<()> {
    let mut args = args.iter();
    let mut files = Vec::new();
    let mut metadata = std::collections::BTreeMap::new();
    let mut extra_imports = Vec::new();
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
                    let import = super::parse_mux_fields(&input)?;
                    metadata.insert(files.len(), import.clone());
                    files.push(import.path);
                } else {
                    files.push(PathBuf::from(input));
                }
            }
            "--auto-subtitle-fix" if name == "mux" => fix_subtitles = flag(&mut args)?,
            "-o" | "--output" if output.is_none() => output = Some(PathBuf::from(next(&mut args)?)),
            "--input-dir" => dir = Some(PathBuf::from(next(&mut args)?)),
            "--pattern" => pattern = Some(next(&mut args)?),
            "--overwrite" => overwrite = flag(&mut args)?,
            "--dry-run" => dry = flag(&mut args)?,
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
                extra_imports.push(super::parse_mux_import(&next(&mut args)?).await?);
            }
            _ => return Err(Error::config("unexpected file tool option, see --help")),
        }
    }
    if let Some(dir) = dir {
        if !files.is_empty() {
            return Err(Error::config("choose -i or --input-dir"));
        }
        if !tokio::fs::metadata(&dir).await?.is_dir() {
            return Err(Error::config("expected an input directory"));
        }
        files.push(dir);
    }
    // Explicit imports follow all positional inputs, including --input-dir.
    for import in extra_imports {
        metadata.insert(files.len(), import.clone());
        files.push(import.path);
    }
    if files.is_empty() {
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
    let ext = inputs::extension(&out);
    if name != "concat" && !matches!(ext.as_str(), "mp4" | "m4a" | "mkv" | "ts") {
        return Err(Error::config("expected MP4, M4A, MKV or TS output"));
    }
    let mut plan = inputs::Plan::resolve(files, name, pattern.as_deref()).await?;
    if let Some(output) = &existing
        && plan.protected.iter().any(|root| output.starts_with(root))
    {
        return Err(Error::config("output overlaps a recording source"));
    }
    let strategy = mode.unwrap_or(if plan.demux {
        FfmpegConcatMode::Demuxer
    } else {
        FfmpegConcatMode::LocalHttp
    });
    for p in &plan.sources {
        if !tokio::fs::metadata(p).await?.is_file() {
            return Err(Error::config("expected a regular file"));
        }
        if existing.is_some() && Some(tokio::fs::canonicalize(p).await?) == existing {
            return Err(Error::config("output overlaps an input"));
        }
    }
    if dry {
        println!("{name} {} inputs -> {}", plan.groups.len(), out.display());
        match name {
            "merge" => println!("FFmpeg {strategy:?}"),
            "mux" => println!("Muxer {muxer}"),
            _ => {}
        }
        if let Some(title) = &title {
            println!("title={title}");
        }
        for (i, (group, import)) in plan.groups.iter().zip(plan.imports(&metadata)).enumerate() {
            let group = &group.paths;
            let import = import.as_ref();
            let language = import
                .and_then(|m| m.language.as_deref())
                .unwrap_or_default();
            let title = import.and_then(|m| m.name.as_deref()).unwrap_or_default();
            println!("[{i}] {} file(s) {language} {title}", group.len());
            for path in group {
                println!("  {}", path.display());
            }
        }
        return Ok(());
    }
    let parent = out
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    tokio::fs::create_dir_all(parent).await?;
    let temp = tempfile::tempdir_in(parent)?;
    let mut paths = plan
        .materialize(
            temp.path(),
            name == "mux",
            name == "merge" && strategy == FfmpegConcatMode::Demuxer,
        )
        .await?;
    let target = temp.path().join(
        out.file_name()
            .ok_or_else(|| Error::config("output file name required"))?,
    );
    if name == "concat" {
        crate::combine_files(&paths, &target).await?;
    } else {
        // Track preparation may omit empty captions. Keep metadata aligned
        // with the actual mux inputs, including any explicit imports.
        let resolved = plan.imports(&metadata);
        let imports = resolved.iter().map(Option::as_ref).collect::<Vec<_>>();
        let mkv = muxer == "mkvmerge";
        let delays = if name == "mux" && fix_subtitles {
            timeline::prepare(
                &mut paths,
                temp.path(),
                ffmpeg.as_deref().unwrap_or(Path::new("ffmpeg")),
                &plan,
            )
            .await?
        } else {
            Vec::new()
        };
        let program = if mkv { mkvmerge } else { ffmpeg }.unwrap_or_else(|| PathBuf::from(&muxer));
        let mut cmd = Command::new(&program);
        cmd.kill_on_drop(true).stdin(Stdio::null());
        let mut server = None;
        if mkv {
            cmd.arg("-o").arg(&target);
        } else {
            cmd.args(["-nostdin", "-loglevel", "error"]);
        }
        if name == "merge" {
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
            cmd.args(["-map", if ext == "m4a" { "0:a" } else { "0" }]);
        } else {
            for (index, (path, &import)) in paths.iter().zip(&imports).enumerate() {
                if let Some(&delay) = delays.get(index).filter(|&&ms| ms > 0) {
                    if mkv {
                        cmd.arg("--sync").arg(format!("0:{delay}"));
                    } else {
                        cmd.arg("-itsoffset")
                            .arg(format!("{:.3}", delay as f64 / 1000.));
                    }
                }
                if mkv {
                    if let Some(lang) = import.and_then(|i| i.language.as_ref()) {
                        cmd.arg("--language").arg(format!("0:{lang}"));
                    }
                    if let Some(label) = import.and_then(|i| i.name.as_ref()) {
                        cmd.arg("--track-name").arg(format!("0:{label}"));
                    }
                } else {
                    cmd.arg("-i");
                }
                cmd.arg(tokio::fs::canonicalize(path).await?);
            }
            if !mkv {
                map_tracks(&mut cmd, &program, &paths, &imports, ext == "m4a").await?;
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
    if tokio::fs::metadata(&target).await?.len() == 0 {
        return Err(Error::mux("local media output is empty"));
    }
    if overwrite {
        tokio::fs::rename(&target, &out).await?;
    } else {
        tokio::fs::hard_link(&target, &out).await?;
    }
    Ok(())
}
