//! CLI defaults use the same schema and parser as explicit arguments.
use super::{
    CLI_SCHEMA, CliOptionSchema, CliSchemaValueKind, Error, PathBuf, Result, is_bool_text,
};
use std::collections::BTreeSet;
use tokio::io::AsyncReadExt;

fn default_path() -> Option<PathBuf> {
    let dir = if cfg!(windows) {
        std::env::var_os("APPDATA").map(PathBuf::from)
    } else {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| std::env::var_os("HOME").map(|v| PathBuf::from(v).join(".config")))
    }?;
    dir.is_absolute()
        .then(|| dir.join("haki-dl").join("config.conf"))
}

fn row(arg: &str) -> Option<&'static CliOptionSchema> {
    let name = arg.split('=').next()?;
    CLI_SCHEMA.iter().find(|row| row.aliases.contains(&name))
}

fn utility_allows(command: &str, option: &str) -> bool {
    match option {
        "ui_language" | "force_ansi_console" | "no_ansi_color" => true,
        "ffmpeg_binary_path" => command != "concat",
        "ffmpeg_concat_mode" => command == "merge",
        "decryption_engine" | "decryption_binary_path" => command == "doctor",
        "auto_subtitle_fix" | "mux_import" => command == "mux",
        _ => false,
    }
}

fn width(tokens: &[String], spec: &CliOptionSchema) -> usize {
    if tokens[0].contains('=') {
        return 1;
    }
    let needs_value = match spec.value_kind {
        CliSchemaValueKind::Flag => tokens.get(1).is_some_and(|v| is_bool_text(v)),
        _ => !matches!(spec.canonical, "help" | "version"),
    };
    let mut end = 1 + usize::from(needs_value);
    if spec.value_kind == CliSchemaValueKind::Repeatable {
        while tokens.get(end).is_some_and(|s| !s.starts_with('-')) {
            end += 1;
        }
    }
    end
}

fn tokenize(input: &str) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for line in input.trim_start_matches('\u{feff}').lines() {
        let mut token = String::new();
        let mut quote = None;
        let mut started = false;
        let mut chars = line.chars().peekable();
        while let Some(c) = chars.next() {
            if let Some(q) = quote {
                if c == q {
                    quote = None;
                } else if c == '\\' && chars.peek() == Some(&q) {
                    chars.next();
                    token.push(q);
                } else {
                    token.push(c);
                }
            } else if c == '#' && !started {
                break;
            } else if c.is_whitespace() {
                if started {
                    out.push(std::mem::take(&mut token));
                    started = false;
                }
            } else {
                started = true;
                if c == '"' || c == '\'' {
                    quote = Some(c);
                } else {
                    token.push(c);
                }
            }
        }
        if quote.is_some() {
            return Err(Error::config("unterminated quote in configuration file"));
        }
        if started {
            out.push(token);
        }
    }
    Ok(out)
}

pub(super) async fn merge(tokens: Vec<String>, automatic: bool) -> Result<Vec<String>> {
    let mut explicit = BTreeSet::new();
    let mut path = None;
    let mut disabled = false;
    let mut args = Vec::new();
    let mut rest = tokens.as_slice();
    while let Some(arg) = rest.first() {
        let Some(spec) = row(arg) else {
            args.push(arg.clone());
            rest = &rest[1..];
            continue;
        };
        let n = width(rest, spec);
        if n > rest.len() {
            return Err(Error::config(format!("{arg} requires a value")));
        }
        let value = arg
            .split_once('=')
            .map(|p| p.1)
            .or_else(|| rest[..n].get(1).map(String::as_str));
        match spec.canonical {
            "config" => {
                if path.is_some() {
                    return Err(Error::config("only one --config is allowed"));
                }
                path = Some(PathBuf::from(
                    value
                        .filter(|v| !v.is_empty() && !v.starts_with("--"))
                        .ok_or_else(|| Error::config("--config requires a file"))?,
                ));
            }
            "no_config" => disabled = value.map(super::parse_bool).transpose()?.unwrap_or(true),
            "generate_completion" | "help" | "version" | "morehelp" => {
                args.extend_from_slice(rest);
                return Ok(args);
            }
            _ => {
                if spec.value_kind != CliSchemaValueKind::Repeatable {
                    explicit.insert(spec.canonical);
                }
                if spec.canonical == "ffmpeg_concat_mode" {
                    explicit.insert("use_ffmpeg_concat_demuxer");
                }
                if spec.canonical == "use_ffmpeg_concat_demuxer"
                    && value.map(super::parse_bool).transpose()?.unwrap_or(true)
                {
                    explicit.insert("ffmpeg_concat_mode");
                }
                args.extend_from_slice(&rest[..n]);
            }
        }
        rest = &rest[n..];
    }
    if disabled && path.is_some() {
        return Err(Error::config("--config and --no-config conflict"));
    }
    if disabled {
        return Ok(args);
    }
    let mandatory = path.is_some();
    let Some(path) = path.or_else(|| automatic.then(default_path).flatten()) else {
        return Ok(args);
    };
    let file = match tokio::fs::File::open(path).await {
        Ok(f) => f,
        Err(e) if !mandatory && e.kind() == std::io::ErrorKind::NotFound => return Ok(args),
        Err(e) => return Err(e.into()),
    };
    const MAX: u64 = 1024 * 1024;
    if !file.metadata().await?.is_file() {
        return Err(Error::config("configuration must be a regular file"));
    }
    let mut data = String::new();
    file.take(MAX + 1).read_to_string(&mut data).await?;
    if data.len() as u64 > MAX {
        return Err(Error::config("configuration exceeds 1 MiB"));
    }
    let defaults = tokenize(&data)?;
    let utility = args
        .first()
        .map(String::as_str)
        .filter(|name| automatic && super::tools::is_command(name));
    let mut rest = defaults.as_slice();
    let mut merged = Vec::new();
    while let Some(arg) = rest.first() {
        let spec = row(arg)
            .ok_or_else(|| Error::config("configuration must contain known options only"))?;
        if matches!(
            spec.canonical,
            "config" | "no_config" | "help" | "version" | "morehelp" | "generate_completion"
        ) {
            return Err(Error::config(
                "configuration may contain download options only",
            ));
        }
        let n = width(rest, spec);
        if n > rest.len()
            || (n > 1 && spec.value_kind != CliSchemaValueKind::Flag && row(&rest[1]).is_some())
        {
            return Err(Error::config(format!(
                "missing value for {}",
                spec.canonical
            )));
        }
        if !explicit.contains(spec.canonical)
            && utility.is_none_or(|name| utility_allows(name, spec.canonical))
        {
            merged.extend_from_slice(&rest[..n]);
        }
        rest = &rest[n..];
    }
    // Keep the command or leading input outside multi-value defaults.
    // Explicit headers and filters follow defaults in their original order.
    let index = usize::from(args.first().is_some_and(|s| !s.starts_with('-')));
    args.splice(index..index, merged);
    Ok(args)
}

pub(super) fn completion() -> String {
    let words = CLI_SCHEMA
        .iter()
        .filter(|r| r.show_in_help)
        .flat_map(|r| r.aliases.iter().copied())
        .chain(["doctor", "concat", "merge", "mux"])
        .map(|w| format!("'{w}'"))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "Register-ArgumentCompleter -Native -CommandName haki-dl -ScriptBlock {{\n    param($wordToComplete, $commandAst, $cursorPosition)\n    @({words}) | Where-Object {{ $_.StartsWith($wordToComplete, [StringComparison]::OrdinalIgnoreCase) }}\n}}"
    )
}
