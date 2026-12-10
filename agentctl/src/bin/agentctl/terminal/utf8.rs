//! Output as UTF-8 a Windows console takes.
//!
//! Rust's standard output refuses bytes that are not UTF-8 when it writes to a Windows console, and the relay would end
//! with that error the first time a program printed some, such as a binary file. A terminal shows a replacement
//! character for them instead, and so does this. Output redirected to a file or a pipe takes any bytes, and keeps
//! them as they are.

/// Turns a program's output into UTF-8, piece by piece.
#[derive(Default)]
pub(super) struct Utf8Output {
    /// The start of a character the last piece ended inside.
    pending: Vec<u8>,
}

impl Utf8Output {
    /// `bytes` as UTF-8, with each sequence that is not UTF-8 replaced by U+FFFD. A character that `bytes` ends
    /// inside is kept for the next piece, which may complete it.
    pub(super) fn decode(&mut self, bytes: &[u8]) -> String {
        let mut rest = std::mem::take(&mut self.pending);
        rest.extend_from_slice(bytes);
        let mut decoded = String::with_capacity(rest.len());
        let mut rest = rest.as_slice();
        loop {
            match std::str::from_utf8(rest) {
                Ok(valid) => {
                    decoded.push_str(valid);
                    return decoded;
                }
                Err(error) => {
                    let (valid, after) = rest.split_at(error.valid_up_to());
                    // `valid_up_to` marks where the bytes stopped being UTF-8.
                    decoded.push_str(std::str::from_utf8(valid).unwrap_or_default());
                    let Some(length) = error.error_len() else {
                        self.pending = after.to_vec();
                        return decoded;
                    };
                    decoded.push(char::REPLACEMENT_CHARACTER);
                    rest = &after[length..];
                }
            }
        }
    }

    /// What is left once the output ends: a replacement character when it ended inside a character.
    pub(super) fn finish(&mut self) -> Option<char> {
        (!std::mem::take(&mut self.pending).is_empty()).then_some(char::REPLACEMENT_CHARACTER)
    }
}

#[cfg(test)]
mod tests {
    use super::Utf8Output;

    #[test]
    fn a_character_split_between_pieces_arrives_whole() {
        let mut output = Utf8Output::default();
        let text = "blåbær ✓".as_bytes();
        let (first, second) = text.split_at(text.len() - 2);
        assert_eq!(output.decode(first), "blåbær ");
        assert_eq!(output.decode(second), "✓");
    }

    #[test]
    fn bytes_that_are_not_utf8_show_as_replacement_characters() {
        let mut output = Utf8Output::default();
        assert_eq!(output.decode(b"a\xffb\xc3(c"), "a\u{fffd}b\u{fffd}(c");
        assert_eq!(output.decode(b"\x1b[0m"), "\x1b[0m");
    }

    #[test]
    fn output_that_ends_inside_a_character_shows_a_replacement_character() {
        let mut output = Utf8Output::default();
        assert_eq!(output.decode(b"a\xe2"), "a");
        assert_eq!(output.finish(), Some('\u{fffd}'));
        assert_eq!(output.finish(), None);
    }
}
