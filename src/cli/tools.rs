//! Local file utilities. Work on a private staging file and install only on success.
mod doctor;
mod inputs;
mod recording;
mod timeline;
use crate::session::{run_media_process, write_concat_sources};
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
        let token = crate::CancellationToken::new();
        let renderer = std::sync::Arc::new(std::sync::Mutex::new(super::ConsoleRenderer::new(
            &Default::default(),
        )));
        let _signals = super::install_console_cancel_handler(&token, renderer);
        match process(name, &args, &token).await {
            Err(Error::UserCancelled) => Ok(ExitCode::from(130)),
            result => result.map(|()| ExitCode::SUCCESS),
        }
    })
}

fn common_options(tokens: &[String]) -> Result<Vec<String>> {
    let mut args = Vec::new();
    let mut rest = tokens.iter().peekable();
    let mut seen = std::collections::BTreeSet::new();
    while let Some(arg) = rest.next() {
        let (key, value) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(k, v)| (k, Some(v)));
        let canonical = if key == "-o" { "--output" } else { key };
        if key.starts_with('-')
            && !matches!(key, "-i" | "--input" | "--mux-import")
            && !seen.insert(canonical)
        {
            return Err(Error::config(format!("{key} may only be specified once")));
        }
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
            _ => {
                args.push(key.to_owned());
                let boolean = matches!(
                    key,
                    "--json" | "--dry-run" | "--overwrite" | "--auto-subtitle-fix"
                );
                if let Some(v) = value {
                    if boolean {
                        super::parse_bool(v)?;
                    }
                    args.push(v.to_owned());
                } else if !boolean || rest.peek().is_some_and(|s| super::is_bool_text(s)) {
                    args.push(
                        rest.next()
                            .ok_or_else(|| Error::config("missing tool option value"))?
                            .clone(),
                    );
                }
            }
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
    ext: &str,
    plan: &inputs::Plan,
) -> Result<()> {
    let audio_only = ext == "m4a";
    let mut index = 0;
    let metadata = imports.iter().any(Option::is_some);
    let mut video = Vec::new();
    for (i, (path, &import)) in paths.iter().zip(imports).enumerate() {
        let infos = if metadata || matches!(ext, "mp4" | "mkv") {
            crate::media_info::probe_input(program, &plan.input(i, path).await?).await?
        } else {
            Vec::new()
        };
        video.extend(
            infos
                .iter()
                .filter(|v| v.media_type.as_deref() == Some("Video"))
                .cloned(),
        );
        if !metadata {
            map_media(cmd, i, audio_only);
            continue;
        }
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
    tag_video(cmd, &video, ext);
    Ok(())
}

fn map_media(cmd: &mut Command, index: usize, audio_only: bool) {
    for kind in ["v", "a", "s"] {
        if !audio_only || kind == "a" {
            cmd.arg("-map").arg(format!("{index}:{kind}?"));
        }
    }
}

fn tag_video(cmd: &mut Command, infos: &[crate::mux::MediaInfo], ext: &str) {
    let format = match ext {
        "mp4" => crate::mux::MuxFormat::Mp4,
        "mkv" => crate::mux::MuxFormat::Mkv,
        _ => return,
    };
    for (i, tag) in crate::mux::video_tags(infos.iter(), format) {
        cmd.arg(format!("-tag:v:{i}")).arg(tag);
    }
}

async fn process(name: &str, args: &[String], token: &crate::CancellationToken) -> Result<()> {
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
                extra_imports.push(
                    token
                        .until_cancelled(super::parse_mux_import(&next(&mut args)?))
                        .await??,
                );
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
        if !overwrite || !tokio::fs::metadata(&out).await?.is_file() {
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
    let mut plan = token
        .until_cancelled(inputs::Plan::resolve(files, name, pattern.as_deref()))
        .await??;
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
    let sources = std::mem::take(&mut plan.sources);
    let validation = token.clone();
    tokio::task::spawn_blocking(move || -> Result<()> {
        let output = existing.map(same_file::Handle::from_path).transpose()?;
        for p in sources {
            validation.check()?;
            if !std::fs::metadata(&p)?.is_file() {
                return Err(Error::config("expected a regular file"));
            }
            // Canonical paths alone miss hard links and drive aliases.
            if let Some(handle) = &output
                && handle == &same_file::Handle::from_path(p)?
            {
                return Err(Error::config("output overlaps an input"));
            }
        }
        Ok(())
    })
    .await
    .map_err(|_| Error::config("input validation failed"))??;
    let out = std::path::absolute(out)?;
    if dry {
        let name = name.to_owned();
        let cancel = token.clone();
        return tokio::task::spawn_blocking(move || -> Result<()> {
            eprintln!("{name} {} inputs -> {}", plan.groups.len(), out.display());
            match name.as_str() {
                "merge" => eprintln!("FFmpeg {strategy:?}"),
                "mux" => eprintln!("Muxer {muxer}"),
                _ => {}
            }
            if let Some(title) = &title {
                eprintln!("title={title}");
            }
            for (i, (group, import)) in plan.groups.iter().zip(plan.imports(&metadata)).enumerate()
            {
                let group = &group.paths;
                let import = import.as_ref();
                let language = import
                    .and_then(|m| m.language.as_deref())
                    .unwrap_or_default();
                let title = import.and_then(|m| m.name.as_deref()).unwrap_or_default();
                eprintln!("[{i}] {} file(s) {language} {title}", group.len());
                for path in group {
                    cancel.check()?;
                    eprintln!("  {}", path.display());
                }
            }
            println!("{name} => {}", out.display());
            Ok(())
        })
        .await
        .map_err(|_| Error::config("input report failed"))?;
    }
    let parent = out
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    tokio::fs::create_dir_all(parent).await?;
    let temp = crate::file_path::directory(parent).await?;
    let mkv = muxer == "mkvmerge";
    eprintln!("Preparing {} input(s)", plan.groups.len());
    let mut paths = token
        .until_cancelled(plan.materialize(
            temp.path(),
            name == "mux",
            name == "merge" && strategy == FfmpegConcatMode::Demuxer,
            mkv,
        ))
        .await??;
    let target = temp.path().join(
        out.file_name()
            .ok_or_else(|| Error::config("output file name required"))?,
    );
    if name == "concat" {
        eprintln!("Joining {} files", paths.len());
        token
            .until_cancelled(crate::combine_files(&paths, &target))
            .await??;
    } else {
        // Track preparation may omit empty captions. Keep metadata aligned
        // with the actual mux inputs, including any explicit imports.
        let resolved = plan.imports(&metadata);
        let imports = resolved.iter().map(Option::as_ref).collect::<Vec<_>>();
        let delays = if name == "mux" && fix_subtitles {
            token
                .until_cancelled(timeline::prepare(
                    &mut paths,
                    temp.path(),
                    ffmpeg.as_deref().unwrap_or(Path::new("ffmpeg")),
                    &plan,
                ))
                .await??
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
                    let input = token
                        .until_cancelled(crate::concat::Input::serve(&paths))
                        .await??;
                    cmd.args(["-i", &input.url]);
                    server = Some(input);
                }
                FfmpegConcatMode::Demuxer => {
                    let list = temp.path().join("files.txt");
                    token
                        .until_cancelled(write_concat_sources(&paths, &list, |i| {
                            plan.servers.get(&i).map(|s| s.url.as_str())
                        }))
                        .await??;
                    if !plan.servers.is_empty() {
                        cmd.args(["-protocol_whitelist", "file,http,tcp"]);
                    }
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
            map_media(&mut cmd, 0, ext == "m4a");
            if matches!(ext.as_str(), "mp4" | "mkv") {
                let infos = token
                    .until_cancelled(crate::media_info::probe_input(
                        &program,
                        &plan.input(0, &paths[0]).await?,
                    ))
                    .await??;
                tag_video(&mut cmd, &infos, &ext);
            }
        } else {
            for (index, (path, &import)) in paths.iter().zip(&imports).enumerate() {
                token.check()?;
                if let Some(&delay) = delays.get(index).filter(|&&ms| ms > 0) {
                    if mkv {
                        cmd.arg("--sync").arg(format!("-1:{delay}"));
                    } else {
                        cmd.arg("-itsoffset")
                            .arg(format!("{:.3}", delay as f64 / 1000.));
                    }
                }
                if mkv {
                    if let Some(lang) = import.and_then(|i| i.language.as_ref()) {
                        cmd.arg("--language").arg(format!("-1:{lang}"));
                    }
                    if let Some(label) = import.and_then(|i| i.name.as_ref()) {
                        cmd.arg("--track-name").arg(format!("-1:{label}"));
                    }
                } else {
                    cmd.arg("-i");
                }
                cmd.arg(plan.input(index, path).await?);
            }
            if !mkv {
                token
                    .until_cancelled(map_tracks(
                        &mut cmd, &program, &paths, &imports, &ext, &plan,
                    ))
                    .await??;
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
            cmd.args(["-c", "copy", "-strict", "unofficial"]);
            if ext == "mp4" && (name == "merge" || fix_subtitles) {
                cmd.args(["-c:s", "mov_text"]);
            }
            if ext != "mkv" {
                cmd.arg(&target);
            }
        }
        eprintln!(
            "{} {} input(s)",
            if name == "merge" { "Merging" } else { "Muxing" },
            paths.len()
        );
        run_media_process(
            cmd,
            (!mkv && ext == "mkv").then_some(target.as_path()),
            token,
            |bytes| {
                if !bytes.is_empty() {
                    let mut message = String::from_utf8_lossy(bytes).into_owned();
                    for source in plan.servers.values().chain(server.iter()) {
                        message = message.replace(&source.url, "local recording");
                    }
                    eprintln!("{}", crate::decrypt::redact_secrets(message.trim_end()));
                }
            },
        )
        .await?;
    }
    let size = tokio::fs::metadata(&target).await?.len();
    if size == 0 {
        return Err(Error::mux("local media output is empty"));
    }
    token.check()?;
    if overwrite {
        tokio::fs::rename(&target, &out).await?;
    } else {
        tokio::fs::hard_link(&target, &out).await?;
    }
    eprintln!("Completed {name} ({size} bytes)");
    println!("{}", out.display());
    Ok(())
}
