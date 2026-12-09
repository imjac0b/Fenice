//! Split Large Messages plugin for Fenice (Discord Phoenix).
//!
//! Automatically splits outgoing messages longer than Discord's 2,000-character limit into clean
//! sequential chunks, preferring paragraph, line, and word boundaries and preserving fenced
//! Markdown code blocks across chunk boundaries.

use fenice_plugin_api::{
    FenicePlugin, Host, OutgoingMessage, OutgoingMessageAction, PluginManifest, SettingDef,
    SettingKind, SettingValue, declare_plugin,
};

const DEFAULT_MAX_CHARS: usize = 2000;

#[derive(Default)]
pub struct SplitLargeMessagesPlugin {
    enabled: bool,
    preserve_code_blocks: bool,
    add_part_numbers: bool,
    toast_on_split: bool,
}

impl FenicePlugin for SplitLargeMessagesPlugin {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            id: "split-large-messages".into(),
            name: "Split Large Messages".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            author: "Fenice".into(),
            description: "Splits outgoing messages over 2,000 characters into clean sequential chunks.".into(),
            settings: vec![
                SettingDef {
                    key: "enabled".into(),
                    label: "Enable Message Splitting".into(),
                    description: "Automatically split outgoing messages that exceed 2,000 characters.".into(),
                    kind: SettingKind::Toggle { default: true },
                },
                SettingDef {
                    key: "preserve_code_blocks".into(),
                    label: "Preserve Code Blocks".into(),
                    description: "Close and reopen fenced ``` code blocks cleanly across split chunks.".into(),
                    kind: SettingKind::Toggle { default: true },
                },
                SettingDef {
                    key: "add_part_numbers".into(),
                    label: "Add Part Numbers".into(),
                    description: "Prefix each split chunk with [1/N] part indicators.".into(),
                    kind: SettingKind::Toggle { default: false },
                },
                SettingDef {
                    key: "toast_on_split".into(),
                    label: "Toast on Split".into(),
                    description: "Show a notification when a large message is split.".into(),
                    kind: SettingKind::Toggle { default: true },
                },
            ],
        }
    }

    fn on_load(&mut self, host: &Host) -> Result<(), String> {
        self.enabled = host.get_bool("enabled", true);
        self.preserve_code_blocks = host.get_bool("preserve_code_blocks", true);
        self.add_part_numbers = host.get_bool("add_part_numbers", false);
        self.toast_on_split = host.get_bool("toast_on_split", true);
        host.info_log("Split Large Messages plugin active");
        Ok(())
    }

    fn on_setting_changed(&mut self, _host: &Host, key: &str, value: &SettingValue) {
        if let SettingValue::Bool(b) = value {
            match key {
                "enabled" => self.enabled = *b,
                "preserve_code_blocks" => self.preserve_code_blocks = *b,
                "add_part_numbers" => self.add_part_numbers = *b,
                "toast_on_split" => self.toast_on_split = *b,
                _ => {}
            }
        }
    }

    fn on_before_send_message(
        &mut self,
        host: &Host,
        msg: &OutgoingMessage,
    ) -> OutgoingMessageAction {
        if !self.enabled || msg.content.chars().count() <= DEFAULT_MAX_CHARS {
            return OutgoingMessageAction::Continue;
        }

        let chunks = split_message(
            &msg.content,
            DEFAULT_MAX_CHARS,
            self.preserve_code_blocks,
            self.add_part_numbers,
        );
        if chunks.len() <= 1 {
            return OutgoingMessageAction::Continue;
        }

        host.info_log(format!(
            "Split {}-char message into {} chunks",
            msg.content.chars().count(),
            chunks.len()
        ));
        if self.toast_on_split {
            host.toast(
                "Split Large Messages",
                format!("Sending {} parts", chunks.len()),
            );
        }
        OutgoingMessageAction::Split(chunks)
    }
}

/// Splits `content` into chunks each at most `max_chars` Unicode scalar values long.
pub fn split_message(
    content: &str,
    max_chars: usize,
    preserve_code_blocks: bool,
    add_part_numbers: bool,
) -> Vec<String> {
    if content.chars().count() <= max_chars || max_chars < 32 {
        return vec![content.to_owned()];
    }

    // Reserve room for optional `[99/99] ` prefix and closing/reopening code fence.
    let prefix_reserve = if add_part_numbers { 10 } else { 0 };
    let fence_reserve = if preserve_code_blocks { 24 } else { 0 };
    let budget = max_chars.saturating_sub(prefix_reserve + fence_reserve).max(16);

    let mut raw_chunks = Vec::new();
    let mut rest = content;
    let mut open_fence: Option<String> = None;

    while !rest.is_empty() {
        let header = open_fence
            .as_ref()
            .map(|lang| format!("```{lang}\n"))
            .unwrap_or_default();
        let avail = budget.saturating_sub(header.chars().count()).max(16);

        if rest.chars().count() <= avail {
            let chunk = format!("{header}{rest}");
            raw_chunks.push(chunk);
            break;
        }

        let split_byte = find_best_split_byte(rest, avail);
        let (head, tail) = rest.split_at(split_byte);
        let mut piece = format!("{header}{}", head.trim_end_matches([' ', '\t']));

        if preserve_code_blocks {
            open_fence = active_code_fence(&piece);
            if open_fence.is_some() {
                if !piece.ends_with('\n') {
                    piece.push('\n');
                }
                piece.push_str("```");
            }
        }

        raw_chunks.push(piece);
        rest = tail.trim_start_matches('\n');
    }

    if add_part_numbers && raw_chunks.len() > 1 {
        let total = raw_chunks.len();
        raw_chunks
            .into_iter()
            .enumerate()
            .map(|(i, chunk)| format!("[{}/{total}]\n{chunk}", i + 1))
            .collect()
    } else {
        raw_chunks
    }
}

fn find_best_split_byte(s: &str, max_chars: usize) -> usize {
    let max_byte = s
        .char_indices()
        .nth(max_chars)
        .map(|(idx, _)| idx)
        .unwrap_or(s.len());
    let window = &s[..max_byte];

    // Prefer splitting after a paragraph break, then newline, then space (in the latter half).
    let min_keep = max_byte / 2;
    if let Some(pos) = window.rfind("\n\n")
        && pos >= min_keep
    {
        return pos + 2;
    }
    if let Some(pos) = window.rfind('\n')
        && pos >= min_keep
    {
        return pos + 1;
    }
    if let Some(pos) = window.rfind(' ')
        && pos >= min_keep
    {
        return pos + 1;
    }
    max_byte
}

/// Scans `chunk` line-by-line and returns `Some(lang)` if a triple-backtick code fence is still
/// open at the end of `chunk`.
fn active_code_fence(chunk: &str) -> Option<String> {
    let mut open: Option<String> = None;
    for line in chunk.lines() {
        let trimmed = line.trim_start();
        if let Some(after) = trimmed.strip_prefix("```") {
            if open.is_some() {
                open = None;
            } else {
                let lang = after.split_whitespace().next().unwrap_or("").to_owned();
                open = Some(lang);
            }
        }
    }
    open
}

declare_plugin!(SplitLargeMessagesPlugin);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_long_text_within_limit() {
        let long = "hello world ".repeat(300);
        let parts = split_message(&long, 2000, true, false);
        assert!(parts.len() >= 2);
        for part in &parts {
            assert!(part.chars().count() <= 2000);
        }
    }

    #[test]
    fn preserves_fenced_code_blocks_across_chunks() {
        let body = "let x = 1;\n".repeat(250);
        let msg = format!("```rust\n{body}```");
        let parts = split_message(&msg, 2000, true, false);
        assert!(parts.len() >= 2);
        assert!(parts[0].ends_with("```"));
        assert!(parts[1].starts_with("```rust\n"));
    }
}
