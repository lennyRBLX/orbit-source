/// The platform encoded by a PlayStation title ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Platform {
    Ps4,
    Ps5,
}

impl Platform {
    /// Parse an uppercase CUSA or PPSA prefix followed by exactly five digits.
    pub fn from_title_id(id: &[u8]) -> Option<Self> {
        Self::from_prefix(Self::title_prefix(id)?)
    }

    pub(crate) fn title_prefix(id: &[u8]) -> Option<&[u8]> {
        let (prefix, digits) = id.split_at_checked(4)?;
        (digits.len() == 5 && digits.iter().all(u8::is_ascii_digit)).then_some(prefix)
    }

    fn from_prefix(prefix: &[u8]) -> Option<Self> {
        match prefix {
            b"CUSA" => Some(Self::Ps4),
            b"PPSA" => Some(Self::Ps5),
            _ => None,
        }
    }
}

/// Every uppercase PlayStation title prefix in the filename must identify the
/// expected title. Filenames without a title prefix are accepted.
#[cfg(feature = "backend")]
pub(crate) fn filename_matches(filename: &[u8], title: &[u8]) -> bool {
    filename.windows(4).enumerate().all(|(offset, prefix)| {
        Platform::from_prefix(prefix).is_none()
            || (filename.get(offset..offset + 9) == Some(title)
                && !filename.get(offset + 9).is_some_and(u8::is_ascii_digit))
    })
}

#[cfg(all(test, feature = "backend"))]
mod tests {
    use super::*;

    #[test]
    fn rejects_other_titles_and_extended_digits_in_filenames() {
        assert!(filename_matches(b"Game.PPSA01234.zip", b"PPSA01234"));
        assert!(filename_matches(b"Game.zip", b"PPSA01234"));
        assert!(!filename_matches(b"Game.PPSA012340.zip", b"PPSA01234"));
        assert!(!filename_matches(
            b"Game.PPSA01234.CUSA01234.zip",
            b"PPSA01234"
        ));
        assert!(!filename_matches(b"Game.PPSA.zip", b"PPSA01234"));
    }
}
