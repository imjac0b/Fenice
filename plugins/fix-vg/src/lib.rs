//! fix.vg plugin for Fenice (Discord Phoenix).
//!
//! Faithful Rust port of `fix-vg/apps/vendetta` + `@fix-vg/provider-catalog`:
//! automatically rewrites selected social links through `fix.vg` (or `ai.fix.vg` / custom host)
//! before sending Discord messages.

use fenice_plugin_api::{
    FenicePlugin, Host, OutgoingMessage, OutgoingMessageAction, PluginManifest, SettingDef,
    SettingKind, SettingValue, declare_plugin,
};

struct ProviderDef {
    id: &'static str,
    display_name: &'static str,
    setting_key: &'static str,
    hostnames: &'static [&'static str],
}

const PROVIDERS: &[ProviderDef] = &[
    ProviderDef {
        id: "twitter",
        display_name: "X (Twitter)",
        setting_key: "provider_twitter",
        hostnames: &[
            "x.com",
            "www.x.com",
            "mobile.x.com",
            "twitter.com",
            "www.twitter.com",
            "mobile.twitter.com",
        ],
    },
    ProviderDef {
        id: "tiktok",
        display_name: "TikTok",
        setting_key: "provider_tiktok",
        hostnames: &[
            "tiktok.com",
            "www.tiktok.com",
            "m.tiktok.com",
            "vt.tiktok.com",
            "vm.tiktok.com",
        ],
    },
    ProviderDef {
        id: "instagram",
        display_name: "Instagram",
        setting_key: "provider_instagram",
        hostnames: &[
            "instagram.com",
            "www.instagram.com",
            "m.instagram.com",
            "ddinstagram.com",
        ],
    },
    ProviderDef {
        id: "reddit",
        display_name: "Reddit",
        setting_key: "provider_reddit",
        hostnames: &[
            "reddit.com",
            "www.reddit.com",
            "old.reddit.com",
            "new.reddit.com",
            "m.reddit.com",
            "redd.it",
            "www.redd.it",
        ],
    },
    ProviderDef {
        id: "github",
        display_name: "GitHub",
        setting_key: "provider_github",
        hostnames: &["github.com", "www.github.com"],
    },
    ProviderDef {
        id: "threads",
        display_name: "Threads",
        setting_key: "provider_threads",
        hostnames: &[
            "threads.com",
            "www.threads.com",
            "threads.net",
            "www.threads.net",
        ],
    },
    ProviderDef {
        id: "linkedin",
        display_name: "LinkedIn",
        setting_key: "provider_linkedin",
        hostnames: &["linkedin.com", "www.linkedin.com", "lnkd.in", "www.lnkd.in"],
    },
    ProviderDef {
        id: "rednote",
        display_name: "RedNote (Xiaohongshu)",
        setting_key: "provider_rednote",
        hostnames: &[
            "xhslink.com",
            "xhslink.cn",
            "www.xiaohongshu.com",
            "xiaohongshu.com",
        ],
    },
    ProviderDef {
        id: "douyin",
        display_name: "Douyin",
        setting_key: "provider_douyin",
        hostnames: &["douyin.com", "www.douyin.com", "v.douyin.com"],
    },
    ProviderDef {
        id: "weibo",
        display_name: "Weibo",
        setting_key: "provider_weibo",
        hostnames: &["weibo.com", "www.weibo.com", "m.weibo.cn"],
    },
    ProviderDef {
        id: "linux-do",
        display_name: "Linux.do",
        setting_key: "provider_linux_do",
        hostnames: &["linux.do", "www.linux.do"],
    },
    ProviderDef {
        id: "weverse",
        display_name: "Weverse",
        setting_key: "provider_weverse",
        hostnames: &["weverse.io", "www.weverse.io"],
    },
    ProviderDef {
        id: "apple-developer",
        display_name: "Apple Developer",
        setting_key: "provider_apple_developer",
        hostnames: &["developer.apple.com", "www.developer.apple.com"],
    },
];

pub struct FixVgPlugin {
    enabled: bool,
    ai_detection: bool,
    toast_on_rewrite: bool,
    host: String,
    language: String,
    provider_enabled: Vec<(&'static str, bool)>,
}

impl Default for FixVgPlugin {
    fn default() -> Self {
        Self {
            enabled: true,
            ai_detection: false,
            toast_on_rewrite: false,
            host: "fix.vg".to_owned(),
            language: String::new(),
            provider_enabled: PROVIDERS.iter().map(|p| (p.id, true)).collect(),
        }
    }
}

impl FixVgPlugin {
    fn is_provider_enabled(&self, id: &str) -> bool {
        self.provider_enabled
            .iter()
            .find(|(pid, _)| *pid == id)
            .map(|(_, on)| *on)
            .unwrap_or(false)
    }

    fn build_fix_vg_host(&self) -> String {
        let host = normalize_host(&self.host);
        if host != "fix.vg" {
            return host;
        }
        let mut parts = Vec::new();
        let lang = normalize_language(&self.language);
        if !lang.is_empty() {
            parts.push(lang.as_str());
        }
        if self.ai_detection {
            parts.push("ai");
        }
        if parts.is_empty() {
            "fix.vg".to_owned()
        } else {
            format!("{}.fix.vg", parts.join("-"))
        }
    }

    fn rewrite_content(&self, content: &str) -> (String, usize) {
        let mut out = String::with_capacity(content.len());
        let mut count = 0usize;
        let bytes = content.as_bytes();
        let mut cursor = 0usize;

        while cursor < bytes.len() {
            let Some(rel) = find_http_start(&content[cursor..]) else {
                out.push_str(&content[cursor..]);
                break;
            };
            let start = cursor + rel;
            out.push_str(&content[cursor..start]);

            let end = find_url_end(content, start);
            let candidate = &content[start..end];
            let rewritten = self.rewrite_url(candidate);
            if rewritten != candidate {
                count += 1;
            }
            out.push_str(&rewritten);
            cursor = end;
        }

        (out, count)
    }

    fn rewrite_url(&self, candidate: &str) -> String {
        let (url, suffix) = split_trailing_punctuation(candidate);
        let Some(parsed) = parse_http_url(url) else {
            return candidate.to_owned();
        };

        let host_lower = parsed.hostname.to_ascii_lowercase();
        if host_lower == "fix.vg" || host_lower.ends_with(".fix.vg") {
            return candidate.to_owned();
        }

        let Some(provider) = find_source_provider(&host_lower) else {
            return candidate.to_owned();
        };
        if !self.is_provider_enabled(provider.id) {
            return candidate.to_owned();
        }

        let base = self.build_fix_vg_host();
        let mut query = parsed.query.to_owned();
        if let Some(comment) = github_comment_locator(&host_lower, parsed.hash) {
            if query.is_empty() {
                query = format!("?comment={comment}");
            } else if !query_has_param(&query, "comment") {
                query.push_str(&format!("&comment={comment}"));
            }
        }

        format!(
            "https://{base}/{}{}{}{}{suffix}",
            parsed.host_port, parsed.path, query, parsed.hash
        )
    }
}

impl FenicePlugin for FixVgPlugin {
    fn manifest(&self) -> PluginManifest {
        let mut settings = vec![
            SettingDef {
                key: "enabled".into(),
                label: "Enable fix.vg Rewriting".into(),
                description: "Automatically rewrite matching social links through fix.vg before sending.".into(),
                kind: SettingKind::Toggle { default: true },
            },
            SettingDef {
                key: "ai_detection".into(),
                label: "AI Detection (ai.fix.vg)".into(),
                description: "Route links through ai.fix.vg to include AI-generated media checks.".into(),
                kind: SettingKind::Toggle { default: false },
            },
            SettingDef {
                key: "toast_on_rewrite".into(),
                label: "Toast on Rewrite".into(),
                description: "Show a notification whenever fix.vg rewrites links in an outgoing message.".into(),
                kind: SettingKind::Toggle { default: false },
            },
        ];

        for p in PROVIDERS {
            settings.push(SettingDef {
                key: p.setting_key.into(),
                label: format!("Rewrite {}", p.display_name),
                description: format!("Rewrite {} links via fix.vg.", p.display_name),
                kind: SettingKind::Toggle { default: true },
            });
        }

        PluginManifest {
            id: "fix-vg".into(),
            name: "fix.vg".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            author: "fix.vg".into(),
            description: "Automatically rewrites selected social links through fix.vg before sending messages.".into(),
            settings,
        }
    }

    fn on_load(&mut self, host: &Host) -> Result<(), String> {
        self.enabled = host.get_bool("enabled", true);
        self.ai_detection = host.get_bool("ai_detection", false);
        self.toast_on_rewrite = host.get_bool("toast_on_rewrite", false);
        self.host = normalize_host(&host.get_string("host", "fix.vg"));
        self.language = normalize_language(&host.get_string("language", ""));
        for (idx, p) in PROVIDERS.iter().enumerate() {
            let on = host.get_bool(p.setting_key, true);
            if let Some(slot) = self.provider_enabled.get_mut(idx) {
                slot.1 = on;
            }
        }
        host.info_log(format!("fix.vg plugin active (target={})", self.build_fix_vg_host()));
        Ok(())
    }

    fn on_setting_changed(&mut self, _host: &Host, key: &str, value: &SettingValue) {
        match (key, value) {
            ("enabled", SettingValue::Bool(b)) => self.enabled = *b,
            ("ai_detection", SettingValue::Bool(b)) => self.ai_detection = *b,
            ("toast_on_rewrite", SettingValue::Bool(b)) => self.toast_on_rewrite = *b,
            ("host", SettingValue::String(s)) => self.host = normalize_host(s),
            ("language", SettingValue::String(s)) => self.language = normalize_language(s),
            (k, SettingValue::Bool(b)) => {
                if let Some(idx) = PROVIDERS.iter().position(|p| p.setting_key == k)
                    && let Some(slot) = self.provider_enabled.get_mut(idx)
                {
                    slot.1 = *b;
                }
            }
            _ => {}
        }
    }

    fn on_before_send_message(
        &mut self,
        host: &Host,
        msg: &OutgoingMessage,
    ) -> OutgoingMessageAction {
        if !self.enabled || msg.content.is_empty() {
            return OutgoingMessageAction::Continue;
        }
        let (rewritten, count) = self.rewrite_content(&msg.content);
        if count == 0 || rewritten == msg.content {
            return OutgoingMessageAction::Continue;
        }
        host.info_log(format!("fix.vg rewrote {count} link(s)"));
        if self.toast_on_rewrite {
            host.toast("fix.vg", format!("Rewrote {count} link(s)"));
        }
        OutgoingMessageAction::Replace(rewritten)
    }
}

struct ParsedUrl<'a> {
    hostname: &'a str,
    host_port: &'a str,
    path: &'a str,
    query: &'a str,
    hash: &'a str,
}

fn parse_http_url(url: &str) -> Option<ParsedUrl<'_>> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .or_else(|| {
            if url.len() >= 8 && url[..8].eq_ignore_ascii_case("https://") {
                Some(&url[8..])
            } else if url.len() >= 7 && url[..7].eq_ignore_ascii_case("http://") {
                Some(&url[7..])
            } else {
                None
            }
        })?;

    let (before_hash, hash) = match rest.find('#') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    let (before_query, query) = match before_hash.find('?') {
        Some(idx) => (&before_hash[..idx], &before_hash[idx..]),
        None => (before_hash, ""),
    };
    let (authority, path) = match before_query.find('/') {
        Some(idx) => (&before_query[..idx], &before_query[idx..]),
        None => (before_query, "/"),
    };
    // Strip optional userinfo (`user@host`).
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let hostname = host_port.split(':').next().unwrap_or(host_port);
    if hostname.is_empty() {
        return None;
    }

    Some(ParsedUrl {
        hostname,
        host_port,
        path,
        query,
        hash,
    })
}

fn find_source_provider(host_lower: &str) -> Option<&'static ProviderDef> {
    PROVIDERS
        .iter()
        .find(|p| p.hostnames.iter().any(|h| *h == host_lower))
}

fn find_http_start(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    for i in 0..bytes.len() {
        if (bytes[i] == b'h' || bytes[i] == b'H')
            && ((i + 8 <= bytes.len() && s[i..i + 8].eq_ignore_ascii_case("https://"))
                || (i + 7 <= bytes.len() && s[i..i + 7].eq_ignore_ascii_case("http://")))
        {
            return Some(i);
        }
    }
    None
}

fn find_url_end(s: &str, start: usize) -> usize {
    for (rel, ch) in s[start..].char_indices() {
        if ch.is_whitespace() || matches!(ch, '<' | '>' | '{' | '}' | '|' | '\\' | '^' | '[' | ']' | '`' | '"')
        {
            return start + rel;
        }
    }
    s.len()
}

fn split_trailing_punctuation(candidate: &str) -> (&str, &str) {
    let mut end = candidate.len();
    while end > 0 {
        let ch = candidate[..end].chars().next_back().unwrap();
        if matches!(ch, '.' | ',' | '!' | '?' | ';' | ':') {
            end -= ch.len_utf8();
        } else {
            break;
        }
    }

    loop {
        let sub = &candidate[..end];
        if sub.ends_with(')') && unmatched_closer_count(sub, '(', ')') > 0 {
            end -= 1;
        } else if sub.ends_with(']') && unmatched_closer_count(sub, '[', ']') > 0 {
            end -= 1;
        } else {
            break;
        }
    }

    (&candidate[..end], &candidate[end..])
}

fn unmatched_closer_count(input: &str, opener: char, closer: char) -> isize {
    let mut opens = 0isize;
    let mut closes = 0isize;
    for ch in input.chars() {
        if ch == opener {
            opens += 1;
        } else if ch == closer {
            closes += 1;
        }
    }
    closes - opens
}

fn github_comment_locator(host_lower: &str, hash: &str) -> Option<String> {
    if host_lower != "github.com" && !host_lower.ends_with(".github.com") {
        return None;
    }
    let locator = hash.strip_prefix('#')?;
    let lower = locator.to_ascii_lowercase();
    let valid = if let Some(rest) = lower.strip_prefix("issuecomment-") {
        !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit())
    } else if let Some(rest) = lower.strip_prefix("discussion") {
        let rest = rest
            .strip_prefix("_r")
            .or_else(|| rest.strip_prefix("-r"))
            .or_else(|| rest.strip_prefix("_diff"))
            .or_else(|| rest.strip_prefix("-diff"))
            .unwrap_or(rest);
        let rest = rest.strip_prefix('-').unwrap_or(rest);
        !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit())
    } else {
        false
    };
    valid.then(|| locator.to_owned())
}

fn query_has_param(query: &str, key: &str) -> bool {
    let q = query.strip_prefix('?').unwrap_or(query);
    q.split('&')
        .any(|pair| pair.split('=').next() == Some(key))
}

fn normalize_host(value: &str) -> String {
    let candidate = value.trim().to_ascii_lowercase();
    if candidate.is_empty() {
        return "fix.vg".to_owned();
    }
    let stripped = candidate
        .strip_prefix("https://")
        .or_else(|| candidate.strip_prefix("http://"))
        .unwrap_or(&candidate);
    let host = stripped
        .split('/')
        .next()
        .unwrap_or("")
        .trim_end_matches('.');
    if host == "fix.vg"
        || (host.ends_with(".fix.vg")
            && host
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.'))
    {
        host.to_owned()
    } else {
        "fix.vg".to_owned()
    }
}

fn normalize_language(value: &str) -> String {
    let lang = value.trim().to_ascii_lowercase();
    if (2..=12).contains(&lang.len())
        && lang
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        lang
    } else {
        String::new()
    }
}

declare_plugin!(FixVgPlugin);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrites_twitter_tiktok_and_github_comments() {
        let plugin = FixVgPlugin::default();
        let (out, n) = plugin.rewrite_content(
            "check https://x.com/luna/status/12345! and (https://github.com/imjac0b/fix-vg/issues/1#issuecomment-42).",
        );
        assert_eq!(n, 2);
        assert_eq!(
            out,
            "check https://fix.vg/x.com/luna/status/12345! and (https://fix.vg/github.com/imjac0b/fix-vg/issues/1?comment=issuecomment-42#issuecomment-42)."
        );
    }

    #[test]
    fn skips_existing_fix_vg_and_supports_ai_subdomain() {
        let mut plugin = FixVgPlugin::default();
        plugin.ai_detection = true;
        let (out, n) = plugin.rewrite_content(
            "already https://fix.vg/x.com/a/status/1 and new https://www.reddit.com/r/rust/comments/abc/hi/",
        );
        assert_eq!(n, 1);
        assert_eq!(
            out,
            "already https://fix.vg/x.com/a/status/1 and new https://ai.fix.vg/www.reddit.com/r/rust/comments/abc/hi/"
        );
    }
}
