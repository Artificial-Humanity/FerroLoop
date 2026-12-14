//! Text envelopes used in Antigravity system messages.

const OPEN: &str = "<SYSTEM_MESSAGE>";
const LINE_OPEN: &str = "\n<SYSTEM_MESSAGE>";
const CLOSE: &str = "</SYSTEM_MESSAGE>";
const PREAMBLE: &str = "The following is a <SYSTEM_MESSAGE>";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SystemMessageBlock<'a> {
    Absent,
    /// An eligible opener occurs only after the last closing tag.
    MissingBody,
    Body(&'a str),
}

/// Inspect a leading block or a line-initial block after the harness preamble.
/// A system turn also permits a line-initial block after ordinary text.
pub fn system_message_block(text: &str, is_system_turn: bool) -> SystemMessageBlock<'_> {
    let trimmed = text.trim();
    if !(trimmed.starts_with(OPEN)
        || ((is_system_turn || trimmed.starts_with(PREAMBLE)) && text.contains(LINE_OPEN)))
    {
        return SystemMessageBlock::Absent;
    }

    let before_close = text.rsplit_once(CLOSE).map_or(text, |(body, _)| body);
    match before_close
        .trim_start()
        .strip_prefix(OPEN)
        .or_else(|| before_close.split_once(LINE_OPEN).map(|(_, rest)| rest))
    {
        Some(body) => SystemMessageBlock::Body(body.trim()),
        None => SystemMessageBlock::MissingBody,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MessageEnvelope<'a> {
    pub sender: Option<&'a str>,
    pub content: &'a str,
}

/// Decode the first line of a native `[Message]` envelope. A missing content
/// field leaves the entire original text available to the caller.
pub fn message_envelope(text: &str) -> Option<MessageEnvelope<'_>> {
    if !text.starts_with("[Message]") {
        return None;
    }
    let first_line = text.split_once('\n').map_or(text, |(line, _)| line);
    let marker = first_line.find(" content=");
    let header = marker.map_or(first_line, |end| &first_line[..end]);
    let sender = header
        .match_indices("sender=")
        .find(|(pos, _)| *pos == 0 || header[..*pos].ends_with(char::is_whitespace))
        .map(|(pos, field)| {
            let token = header[pos + field.len()..]
                .split(char::is_whitespace)
                .next()
                .unwrap_or_default();
            clean_sender_token(token)
        });
    let content = marker.map_or(text, |pos| text[pos + " content=".len()..].trim());
    Some(MessageEnvelope { sender, content })
}

fn clean_sender_token(mut sender: &str) -> &str {
    loop {
        let previous = sender;
        sender = sender.trim_matches(['"', '\'']);
        sender = sender.trim_end_matches([',', ';', ']', ')', '}']);
        sender = sender.trim_matches(['"', '\'']);
        if sender == previous {
            return sender;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_blocks_keep_anchoring_and_last_closing_tag() {
        use SystemMessageBlock::*;
        let quoted =
            "please retain\n<SYSTEM_MESSAGE> first </SYSTEM_MESSAGE> middle </SYSTEM_MESSAGE>";
        assert_eq!(system_message_block(quoted, false), Absent);
        assert_eq!(
            system_message_block(quoted, true),
            Body("first </SYSTEM_MESSAGE> middle")
        );
        assert_eq!(
            system_message_block("\u{2003}<SYSTEM_MESSAGE> λ  ", false),
            Body("λ")
        );
        assert_eq!(
            system_message_block(
                "The following is a <SYSTEM_MESSAGE> preamble\n<SYSTEM_MESSAGE>\t",
                false
            ),
            Body("")
        );
        assert_eq!(
            system_message_block("prefix </SYSTEM_MESSAGE>\n<SYSTEM_MESSAGE> late", true),
            MissingBody
        );
        assert_eq!(
            system_message_block("prefix\n <SYSTEM_MESSAGE> spaced", true),
            Absent
        );
    }

    #[test]
    fn message_header_keeps_only_native_fields_from_its_first_line() {
        let envelope = message_envelope("[Message] x-sender=wrong\u{2003}sender=\"'A/task-X';\" sender=later content=  body\nλ  ").unwrap();
        assert_eq!(envelope.sender, Some("A/task-X"));
        assert_eq!(envelope.content, "body\nλ");
        let no_body = "[Message] sender=\n content=body";
        assert_eq!(
            message_envelope(no_body),
            Some(MessageEnvelope {
                sender: Some(""),
                content: no_body
            })
        );
        assert_eq!(
            message_envelope("[Message] content=sender=body")
                .unwrap()
                .sender,
            None
        );
        assert_eq!(message_envelope("[message] sender=no"), None);
    }
}
