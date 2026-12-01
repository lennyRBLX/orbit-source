use std::ffi::CStr;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageFormat {
    Ffpkg,
    ExFat,
    Ffpfs,
    Ffpfsc,
}

impl ImageFormat {
    const ALL: [Self; 4] = [Self::Ffpkg, Self::ExFat, Self::Ffpfs, Self::Ffpfsc];

    pub fn from_suffix(suffix: &[u8]) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|format| format.suffix().to_bytes().eq_ignore_ascii_case(suffix))
    }

    pub fn from_name(name: &[u8]) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|format| format.name().to_bytes() == name)
    }

    pub fn from_filename(filename: &[u8]) -> Option<Self> {
        let dot = filename.iter().rposition(|&byte| byte == b'.')?;
        Self::from_suffix(&filename[dot..])
    }

    pub fn name(self) -> &'static CStr {
        match self {
            Self::Ffpkg => c"FFPKG",
            Self::ExFat => c"exFAT",
            Self::Ffpfs => c"FFPFS",
            Self::Ffpfsc => c"FFPFSC",
        }
    }

    pub fn suffix(self) -> &'static CStr {
        match self {
            Self::Ffpkg => c".ffpkg",
            Self::ExFat => c".exfat",
            Self::Ffpfs => c".ffpfs",
            Self::Ffpfsc => c".ffpfsc",
        }
    }
}
