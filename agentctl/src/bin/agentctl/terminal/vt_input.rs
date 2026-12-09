//! A Windows console's virtual terminal input, turned into the bytes a terminal sends.
//!
//! In virtual terminal input mode the console sends what a terminal would, such as the escape sequence for a key with
//! a modifier or a mouse report, as characters, one UTF-16 code unit per input record. Size changes still arrive as
//! records of their own. This keeps the order of the two and joins the characters into UTF-8.

/// What one of the console's input records means to the relay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Record {
    /// A UTF-16 code unit of what the console sends.
    Unit(u16),
    /// The console changed size.
    Resized,
}

/// What a batch of records comes to, in order.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Decoded {
    /// Bytes to pass to the program.
    Bytes(Vec<u8>),
    /// The console changed size.
    Resized,
}

/// Turns the console's records into bytes, batch by batch.
#[derive(Default)]
pub(super) struct VtInput {
    /// The first half of a character that the last batch ended inside.
    high: Option<u16>,
}

impl VtInput {
    /// What `records` come to. The characters between two size changes come out as one piece of bytes, so an escape
    /// sequence or a paste reaches the program whole. A character that the batch ends inside is kept for the next
    /// batch, which may complete it, and half of one that never gets its other half becomes U+FFFD.
    pub(super) fn decode(&mut self, records: impl IntoIterator<Item = Record>) -> Vec<Decoded> {
        let mut decoded = Vec::new();
        let mut text = String::new();
        for record in records {
            match record {
                Record::Unit(unit) => self.push(&mut text, unit),
                Record::Resized => {
                    if !text.is_empty() {
                        decoded.push(Decoded::Bytes(std::mem::take(&mut text).into_bytes()));
                    }
                    decoded.push(Decoded::Resized);
                }
            }
        }
        if !text.is_empty() {
            decoded.push(Decoded::Bytes(text.into_bytes()));
        }
        decoded
    }

    fn push(&mut self, text: &mut String, unit: u16) {
        let pending = self.high.take();
        if (0xD800..0xDC00).contains(&unit) {
            if pending.is_some() {
                text.push(char::REPLACEMENT_CHARACTER);
            }
            self.high = Some(unit);
            return;
        }
        let units = pending.map_or_else(|| vec![unit], |high| vec![high, unit]);
        // A high half followed by anything but a low half is two characters: the lone half, and this one.
        for character in char::decode_utf16(units) {
            text.push(character.unwrap_or(char::REPLACEMENT_CHARACTER));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Decoded, Record, VtInput};

    fn units(text: &str) -> Vec<Record> {
        text.encode_utf16().map(Record::Unit).collect()
    }

    #[test]
    fn characters_come_out_as_one_piece_of_utf8() {
        let mut input = VtInput::default();
        assert_eq!(input.decode(units("blåbær")), vec![Decoded::Bytes("blåbær".into())]);
    }

    #[test]
    fn an_escape_sequence_passes_as_it_is() {
        let mut input = VtInput::default();
        // Ctrl+← and a mouse wheel report, as the console sends them.
        let sent = "\x1b[1;5D\x1b[<64;10;5M";
        assert_eq!(input.decode(units(sent)), vec![Decoded::Bytes(sent.into())]);
    }

    #[test]
    fn a_character_split_between_batches_arrives_whole() {
        let mut input = VtInput::default();
        let emoji = units("🙂");
        assert_eq!(input.decode(emoji[..1].to_vec()), vec![]);
        assert_eq!(input.decode(emoji[1..].to_vec()), vec![Decoded::Bytes("🙂".into())]);
    }

    #[test]
    fn half_a_character_becomes_a_replacement_character() {
        let mut input = VtInput::default();
        let high = Record::Unit(0xD83D);
        let low = Record::Unit(0xDE42);
        assert_eq!(
            input.decode([low, Record::Unit(u16::from(b'a'))]),
            vec![Decoded::Bytes("\u{fffd}a".into())]
        );
        assert_eq!(
            input.decode([high, Record::Unit(u16::from(b'b'))]),
            vec![Decoded::Bytes("\u{fffd}b".into())]
        );
        assert_eq!(
            input.decode([high, high, low]),
            vec![Decoded::Bytes("\u{fffd}🙂".into())]
        );
    }

    #[test]
    fn a_size_change_keeps_its_place_between_characters() {
        let mut input = VtInput::default();
        let mut records = units("ab");
        records.push(Record::Resized);
        records.extend(units("c"));
        assert_eq!(
            input.decode(records),
            vec![
                Decoded::Bytes(b"ab".to_vec()),
                Decoded::Resized,
                Decoded::Bytes(b"c".to_vec())
            ]
        );
        assert_eq!(input.decode([Record::Resized]), vec![Decoded::Resized]);
    }
}
