use anyhow::{Context, Result, ensure};

pub fn read(dir: &std::path::Path) -> Result<String> {
    let path = dir.join("server.properties");
    match std::fs::read_to_string(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        other => other.with_context(|| format!("无法读取 {}", path.display())),
    }
}

pub const FIELDS: [(&str, &str, &str); 7] = [
    ("server-port", "监听端口", "25565"),
    ("max-players", "最大人数", "20"),
    ("online-mode", "正版验证", "true"),
    ("gamemode", "游戏模式", "survival"),
    ("difficulty", "难度", "easy"),
    ("motd", "服务器标语", "A Minecraft Server"),
    ("white-list", "白名单", "false"),
];
pub const DEFAULTS: &str = "server-port=25565\nonline-mode=true\nwhite-list=false\n";

fn entry(line: &str) -> Option<(&str, &str)> {
    let line = line.trim_start();
    if line.starts_with(['#', '!']) {
        return None;
    }
    let mut escaped = false;
    let end = line
        .char_indices()
        .find_map(|(i, c)| {
            if escaped {
                escaped = false;
                return None;
            }
            if c == '\\' {
                escaped = true;
                return None;
            }
            (c == '=' || c == ':' || c.is_ascii_whitespace()).then_some(i)
        })
        .unwrap_or(line.len());
    let rest = line[end..].trim_start();
    Some((
        &line[..end],
        rest.strip_prefix(['=', ':']).unwrap_or(rest).trim_start(),
    ))
}

fn logical_lines(raw: &str) -> impl Iterator<Item = String> + '_ {
    let mut lines = raw.lines();
    std::iter::from_fn(move || {
        let mut line = lines.next()?.to_owned();
        if line.trim_start().starts_with(['#', '!']) {
            return Some(line);
        }
        while line.chars().rev().take_while(|&c| c == '\\').count() % 2 == 1 {
            let Some(next) = lines.next() else { break };
            line.push('\n');
            line.push_str(next);
        }
        Some(line)
    })
}

fn decoded(raw: &str) -> String {
    let mut units = Vec::new();
    let mut chars = raw.chars().peekable();
    while let Some(mut c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('\n') => {
                    while chars
                        .next_if(|c| matches!(c, ' ' | '\t' | '\x0c'))
                        .is_some()
                    {}
                    continue;
                }
                Some('u') => {
                    let mut digits = chars.clone();
                    let hex: String = digits.by_ref().take(4).collect();
                    if hex.len() == 4
                        && let Ok(unit) = u16::from_str_radix(&hex, 16)
                    {
                        units.push(unit);
                        chars = digits;
                        continue;
                    }
                    c = 'u';
                }
                Some(next) => {
                    c = match next {
                        't' => '\t',
                        'n' => '\n',
                        'r' => '\r',
                        'f' => '\x0c',
                        other => other,
                    }
                }
                None => break,
            }
        }
        units.extend_from_slice(c.encode_utf16(&mut [0; 2]));
    }
    String::from_utf16_lossy(&units)
}

fn encoded(value: &str) -> String {
    use std::fmt::Write;
    let mut text = String::new();
    for (i, unit) in value.encode_utf16().enumerate() {
        match unit {
            92 => text.push_str("\\\\"),
            32 if i == 0 => text.push_str("\\ "),
            32..=126 => text.push(unit as u8 as char),
            _ => write!(text, "\\u{unit:04x}").expect("writing to String"),
        }
    }
    text
}

pub fn value(raw: &str, key: &str) -> Option<String> {
    logical_lines(raw)
        .filter_map(|line| {
            let (k, v) = entry(&line)?;
            (decoded(k) == key).then(|| decoded(v))
        })
        .last()
}

pub fn values(raw: &str) -> Vec<String> {
    let mut values: Vec<_> = FIELDS.iter().map(|(_, _, v)| v.to_string()).collect();
    for line in logical_lines(raw) {
        if let Some((k, v)) = entry(&line)
            && let Some(i) = FIELDS.iter().position(|f| f.0 == decoded(k))
        {
            values[i] = decoded(v);
        }
    }
    values
}

pub fn update(raw: &str, values: &[String]) -> Result<String> {
    ensure!(values.len() == FIELDS.len(), "配置项数量错误");
    ensure!(
        values[0].parse::<u16>().is_ok_and(|n| n > 0),
        "端口必须在 1 至 65535 之间"
    );
    ensure!(
        values[1]
            .parse::<u32>()
            .is_ok_and(|n| n > 0 && n <= i32::MAX as u32),
        "最大人数无效"
    );
    for i in [2, 6] {
        ensure!(
            matches!(values[i].as_str(), "true" | "false"),
            "{} 需要 true 或 false",
            FIELDS[i].1
        );
    }
    ensure!(
        matches!(
            values[3].as_str(),
            "survival" | "creative" | "adventure" | "spectator" | "0" | "1" | "2" | "3"
        ),
        "游戏模式无效"
    );
    ensure!(
        matches!(
            values[4].as_str(),
            "peaceful" | "easy" | "normal" | "hard" | "0" | "1" | "2" | "3"
        ),
        "难度无效"
    );
    let old = self::values(raw);
    let mut result = String::new();
    for line in logical_lines(raw) {
        if let Some((k, _)) = entry(&line)
            && let Some(i) = FIELDS.iter().position(|f| f.0 == decoded(k))
            && old[i] != values[i]
        {
            continue;
        }
        result.push_str(&line);
        result.push('\n');
    }
    for (i, (k, _, _)) in FIELDS.iter().enumerate() {
        if old[i] != values[i] {
            ensure!(!values[i].contains(['\n', '\r']), "配置值必须为单行");
            result.push_str(&format!("{k}={}\n", encoded(&values[i])));
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unicode_and_backslashes_roundtrip() {
        let raw = "# comment\\\nserver-port=25566\nmotd=\\u6d4b\\u8bd5\\\\path\n";
        let mut fields = values(raw);
        assert_eq!(fields[0], "25566");
        assert_eq!(fields[5], "测试\\path");
        fields[5] = " 服务器🐣\\".into();
        assert_eq!(values(&update(raw, &fields).unwrap()), fields);
    }

    #[test]
    fn preserve_unknown_multiline_and_comments() {
        let raw = "# keep\ncustom=abc\\\nserver-port=part-of-custom\nserver-port: 25565\n";
        let mut edits = values(raw);
        edits[0] = "25566".into();
        let saved = update(raw, &edits).unwrap();
        assert_eq!(
            saved,
            raw.replace("server-port: 25565", "server-port=25566")
        );
        assert_eq!(values(&saved), edits);
    }
}
