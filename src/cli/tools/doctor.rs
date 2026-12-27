//! Offline tool diagnostics. Drain both pipes, retaining only a short banner.
use super::{Command, Error, ExitCode, PathBuf, Result, Stdio, next};
use crate::observability::{array_json, json_string, object_json};
use crate::session::find_runtime_tool;

#[derive(Default)]
struct Report {
    name: &'static str,
    required: bool,
    configured: bool,
    path: Option<PathBuf>,
    status: &'static str,
    version: Option<String>,
    exit_code: Option<i32>,
    detail: Option<String>,
}

impl Report {
    fn json(&self) -> String {
        let nullable = |v: Option<&str>| v.map(json_string).unwrap_or_else(|| "null".into());
        object_json(
            &[
                ("name".into(), json_string(self.name)),
                ("required".into(), self.required.to_string()),
                ("configured".into(), self.configured.to_string()),
                (
                    "path".into(),
                    nullable(self.path.as_ref().and_then(|p| p.to_str())),
                ),
                ("status".into(), json_string(self.status)),
                ("version".into(), nullable(self.version.as_deref())),
                (
                    "exitCode".into(),
                    self.exit_code
                        .map_or_else(|| "null".to_owned(), |v| v.to_string()),
                ),
                ("detail".into(), nullable(self.detail.as_deref())),
            ],
            4,
        )
    }
}
use std::time::Duration;

pub(super) async fn run(args: &[String]) -> Result<ExitCode> {
    let mut args = args.iter();
    let mut json = false;
    let mut timeout = 5u64;
    let mut engine = crate::DecryptionEngine::Mp4decrypt;
    let mut decrypt_binary = None;
    let mut binaries = vec![
        ("ffmpeg", None),
        ("mkvmerge", None),
        ("mp4decrypt", None),
        ("shaka-packager", None),
    ];
    while let Some(opt) = args.next() {
        match opt.as_str() {
            "--json" => json = super::flag(&mut args)?,
            "--decryption-engine" => {
                engine = crate::cli::parse_decryption_engine(&next(&mut args)?)?
            }
            "--decryption-binary-path" => decrypt_binary = Some(PathBuf::from(next(&mut args)?)),
            "--tool-timeout" => {
                timeout = next(&mut args)?
                    .parse()
                    .ok()
                    .filter(|v| *v <= u64::from(u32::MAX - 1) / 1000)
                    .ok_or_else(|| Error::config("invalid tool timeout in seconds"))?
            }
            "--ffmpeg-binary-path" => binaries[0].1 = Some(PathBuf::from(next(&mut args)?)),
            "--mkvmerge-binary-path" => binaries[1].1 = Some(PathBuf::from(next(&mut args)?)),
            _ => return Err(Error::config("unknown doctor option")),
        }
    }
    if let Some(path) = decrypt_binary {
        let index = match engine {
            crate::DecryptionEngine::Ffmpeg => {
                binaries.push(("ffmpeg (decryption)", None));
                binaries.len() - 1
            }
            crate::DecryptionEngine::Mp4decrypt => 2,
            crate::DecryptionEngine::ShakaPackager => 3,
            crate::DecryptionEngine::Mp4forge => {
                return Err(Error::config("mp4forge does not use a binary path"));
            }
        };
        binaries[index].1 = Some(path);
    }
    let mut tasks = tokio::task::JoinSet::new();
    let mut reports = std::iter::repeat_with(Report::default)
        .take(binaries.len())
        .collect::<Vec<_>>();
    for (i, (name, path)) in binaries.into_iter().enumerate() {
        tasks.spawn(async move {
            let aliases = if name == "shaka-packager" {
                vec![name, "shaka_packager", "packager"]
            } else {
                vec![name]
            };
            let configured = path.is_some();
            let path = match path {
                Some(p) => Some(p),
                None => find_runtime_tool(&aliases).await,
            };
            let mut report = Report {
                name,
                required: name == "ffmpeg",
                configured,
                status: "missing",
                ..Report::default()
            };
            if let Some(binary) = path {
                report.status = if timeout == 0 {
                    probe(name, &binary, &mut report).await
                } else {
                    tokio::time::timeout(
                        Duration::from_secs(timeout),
                        probe(name, &binary, &mut report),
                    )
                    .await
                    .unwrap_or("timeout")
                };
                report.path = Some(binary);
            }
            (i, report)
        });
    }
    while let Some(task) = tasks.join_next().await {
        let (i, report) = task.map_err(|_| Error::config("diagnostic worker failed"))?;
        reports[i] = report;
    }
    let success = reports
        .iter()
        .all(|r| r.status == "ok" || !(r.required || r.configured));
    if json {
        // Preserve the original boolean fields for existing clients.
        let mut fields = vec![
            ("mp4forge".into(), cfg!(feature = "mp4forge").to_string()),
            ("os".into(), json_string(std::env::consts::OS)),
            ("arch".into(), json_string(std::env::consts::ARCH)),
        ];
        fields.extend(
            reports
                .iter()
                .map(|r| (r.name.to_owned(), (r.status == "ok").to_string())),
        );
        let tools = reports.iter().map(Report::json).collect::<Vec<_>>();
        fields.push(("tools".into(), array_json(&tools, 2)));
        println!("{}", object_json(&fields, 0));
    } else {
        for report in reports {
            println!(
                "{}  {}  {}",
                report.name,
                report.status,
                report.version.or(report.detail).unwrap_or_default()
            );
        }
        println!(
            "mp4forge  {}",
            if cfg!(feature = "mp4forge") {
                "available"
            } else {
                "unavailable"
            }
        );
    }
    Ok(if success {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

async fn banner(mut stream: impl tokio::io::AsyncRead + Unpin) -> std::io::Result<String> {
    use tokio::io::AsyncReadExt;
    let mut bytes = Vec::new();
    (&mut stream).take(8192).read_to_end(&mut bytes).await?;
    tokio::io::copy(&mut stream, &mut tokio::io::sink()).await?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

async fn probe(name: &str, path: &std::path::Path, report: &mut Report) -> &'static str {
    let mut cmd = Command::new(path);
    match name {
        "mp4decrypt" => {}
        "ffmpeg" | "ffmpeg (decryption)" => {
            cmd.arg("-version");
        }
        _ => {
            cmd.arg("--version");
        }
    }
    let mut child = match cmd
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(e) => {
            report.detail = Some(e.to_string());
            return "error";
        }
    };
    let (Some(out), Some(err)) = (child.stdout.take(), child.stderr.take()) else {
        return "error";
    };
    let Ok((status, stdout, stderr)) = tokio::try_join!(child.wait(), banner(out), banner(err))
    else {
        return "error";
    };
    report.exit_code = status.code();
    let lines = stdout
        .lines()
        .chain(stderr.lines())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let Some(line) = lines.clone().find(|line| {
        let s = line.to_ascii_lowercase();
        match name {
            "mp4decrypt" => s.contains("mp4 decrypter") && s.contains("version"),
            "shaka-packager" => s.contains("packager"),
            "mkvmerge" => s.starts_with("mkvmerge"),
            _ => s.starts_with("ffmpeg version "),
        }
    }) else {
        report.detail = Some("unrecognized tool version".into());
        return "error";
    };
    report.version = Some(crate::decrypt::redact_secrets(
        &line.chars().take(200).collect::<String>(),
    ));
    if status.success() || (name == "mp4decrypt" && status.code() == Some(1)) {
        "ok"
    } else {
        "error"
    }
}
