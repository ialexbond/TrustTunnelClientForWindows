//! The country of the server, for the card of the panel (Phase 13, D-04).
//!
//! The server asks about itself. Asked from this PC, the service would see the address of the user
//! next to the address of his server.

use super::super::*;
use russh::client;
use serde::{Deserialize, Serialize};

/// Without an address the service answers for the one the request comes from.
const ASK: &str = "curl -fsS --max-time 8 https://ipwho.is/ 2>/dev/null";

/// The same fields as `GeoIpInfo` in useServerGeoIp.ts.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct GeoIpInfo {
    pub country: String,
    pub country_code: String,
    pub flag_emoji: String,
}

/// The fields of the ipwho.is answer that are used.
#[derive(Deserialize)]
struct IpWhoResponse {
    success: bool,
    country: Option<String>,
    country_code: Option<String>,
    flag: Option<IpWhoFlag>,
}

#[derive(Deserialize)]
struct IpWhoFlag {
    emoji: Option<String>,
}

pub async fn get_server_geoip(
    _app: &tauri::AppHandle,
    handle: &client::Handle<SshHandler>,
) -> Result<GeoIpInfo, String> {
    let (answer, exit) = exec_command_quiet(handle, ASK).await?;
    country_of_answer(&answer, exit).map_err(str::to_string)
}

/// The exit codes are those of curl: 22 is an answer with an HTTP error, 28 a timeout.
fn country_of_answer(answer: &str, exit: i32) -> Result<GeoIpInfo, &'static str> {
    match exit {
        0 => {}
        22 => return Err("GEOIP_RATE_LIMITED"),
        28 => return Err("GEOIP_TIMEOUT"),
        _ => return Err("GEOIP_NO_NETWORK"),
    }
    let body = serde_json::from_str::<IpWhoResponse>(answer)
        .ok()
        .filter(|body| body.success)
        .ok_or("GEOIP_INVALID_RESPONSE")?;
    Ok(GeoIpInfo {
        country: body.country.unwrap_or_default(),
        country_code: body.country_code.unwrap_or_default(),
        flag_emoji: body.flag.and_then(|f| f.emoji).unwrap_or_default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_server_asks_about_itself() {
        // No address of the user or of the server is in the request.
        assert!(ASK.contains(" https://ipwho.is/ "));
    }

    #[test]
    fn a_good_answer_gives_the_country_and_its_flag() {
        let flag = "\u{1f1fa}\u{1f1f8}";
        let answer = format!(
            r#"{{"success": true, "country": "United States", "country_code": "US",
                "flag": {{"emoji": "{flag}"}}, "ip": "203.0.113.4"}}"#
        );
        assert_eq!(
            country_of_answer(&answer, 0),
            Ok(GeoIpInfo {
                country: "United States".into(),
                country_code: "US".into(),
                flag_emoji: flag.into(),
            })
        );
    }

    #[test]
    fn everything_else_is_a_stable_code() {
        let refused = r#"{"success": false, "message": "Reserved range"}"#;
        for (answer, exit, code) in [
            (refused, 0, "GEOIP_INVALID_RESPONSE"),
            ("<html>", 0, "GEOIP_INVALID_RESPONSE"),
            ("", 22, "GEOIP_RATE_LIMITED"),
            ("", 28, "GEOIP_TIMEOUT"),
            ("", 6, "GEOIP_NO_NETWORK"),
            ("", 127, "GEOIP_NO_NETWORK"),
        ] {
            assert_eq!(country_of_answer(answer, exit), Err(code), "{exit}");
        }
    }
}
