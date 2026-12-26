//! What Windows and the VPN answer, as closed words and numbers. The lines of the log take nothing
//! else: a text of Windows can hold the name of the thing that failed.

use crate::commands::vpn::VpnStatus;

/// What Windows says about the Mobile Hotspot.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum TsWord {
    On,
    Off,
    Trans,
    /// Windows answered, but with `Unknown` or a number this list does not name.
    Unk,
    /// Not read: the hotspot service was not running, or no connection profile exists.
    Na,
    /// The read failed.
    Err,
}

impl TsWord {
    /// `TetheringOperationalState` as the number Windows gives: Unknown 0, On 1, Off 2,
    /// InTransition 3. Any other number is `Unk`, never a guess.
    pub(crate) fn from_state(state: i32) -> TsWord {
        match state {
            1 => TsWord::On,
            2 => TsWord::Off,
            3 => TsWord::Trans,
            _ => TsWord::Unk,
        }
    }
}

/// The wire word of a VPN status, equal to its serde string.
pub(crate) fn vpn_word(status: VpnStatus) -> &'static str {
    match status {
        VpnStatus::Disconnected => "disconnected",
        VpnStatus::Connecting => "connecting",
        VpnStatus::Connected => "connected",
        VpnStatus::Disconnecting => "disconnecting",
        VpnStatus::Recovering => "recovering",
        VpnStatus::Reconnecting => "reconnecting",
        VpnStatus::Error => "error",
    }
}

/// A failed Windows call, kept as the number Windows gave and nothing else.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct ErrCode(u32);

impl ErrCode {
    /// A Win32 error number, as the HRESULT that wraps it (facility 7).
    pub(crate) fn from_win32(code: u32) -> Self {
        Self(0x8007_0000 | (code & 0xFFFF))
    }

    /// An HRESULT as the number Windows gave.
    pub(crate) fn from_hresult(code: i32) -> Self {
        Self(code as u32)
    }

    /// `0x` and eight lower-case hex digits, an underscore, and the facility word.
    pub(crate) fn token(self) -> String {
        let facility = match (self.0 >> 16) & 0x7FF {
            7 => "w32",
            1 => "rpc",
            4 => "itf",
            0 => "com",
            _ => "other",
        };
        format!("{:#010x}_{facility}", self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_state_number_outside_the_list_is_no_guess() {
        for (number, word) in [
            (0, TsWord::Unk),
            (1, TsWord::On),
            (2, TsWord::Off),
            (3, TsWord::Trans),
            (4, TsWord::Unk),
            (-1, TsWord::Unk),
            (i32::MAX, TsWord::Unk),
        ] {
            assert_eq!(TsWord::from_state(number), word, "{number}");
        }
    }

    #[test]
    fn every_vpn_status_has_its_wire_word() {
        let all = [
            VpnStatus::Disconnected,
            VpnStatus::Connecting,
            VpnStatus::Connected,
            VpnStatus::Disconnecting,
            VpnStatus::Recovering,
            VpnStatus::Reconnecting,
            VpnStatus::Error,
        ];
        for status in all {
            let wire = serde_json::to_string(&status).expect("the status serializes");
            assert_eq!(
                vpn_word(status),
                wire.trim_matches('"'),
                "the word must stay the serde wire string"
            );
        }
    }

    #[test]
    fn error_class_comes_from_the_facility() {
        assert_eq!(ErrCode::from_win32(5).token(), "0x80070005_w32");
        assert_eq!(ErrCode::from_win32(0x1_0005).token(), "0x80070005_w32");
        assert_eq!(ErrCode(0x8001_0105).token(), "0x80010105_rpc");
        assert_eq!(ErrCode(0x8004_0154).token(), "0x80040154_itf");
        assert_eq!(ErrCode(0x8000_4005).token(), "0x80004005_com");
        assert_eq!(ErrCode(0x8002_0003).token(), "0x80020003_other");
        // Eight digits always, lower case, and no text a Windows message could add.
        let token = ErrCode(0x0000_00AB).token();
        assert_eq!(token, "0x000000ab_com");
        assert!(token
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'));
    }
}
