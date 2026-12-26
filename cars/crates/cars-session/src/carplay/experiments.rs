// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/config/UltraExperiments.kt).

//! Switches for the CarPlay Ultra experiments: each changes one thing the iPhone is told, for one start of the app.

use crate::SessionError;
use crate::carplay::config::CarPlayConfig;

/// Overrides the receiver's AirPlay version.
pub const SOURCE_VERSION_VARIABLE: &str = "CHAIRPLAY_SOURCE_VERSION";
/// 0 leaves route guidance out of the Bluetooth link's iAP2 identification.
pub const BOOTSTRAP_ROUTE_GUIDANCE_VARIABLE: &str = "CHAIRPLAY_BOOTSTRAP_ROUTE_GUIDANCE";
/// 0 leaves CarPlayAvailability and CarPlayStartSession out of the identification on every link.
pub const CARPLAY_AVAILABILITY_VARIABLE: &str = "CHAIRPLAY_CARPLAY_AVAILABILITY";

/// Looks up one environment variable.
pub type Environment<'a> = &'a dyn Fn(&str) -> Option<String>;

fn process(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// The AirPlay version the receiver tells the iPhone in /info, the Bonjour TXT record and CarPlayStartSession:
/// [`SOURCE_VERSION_VARIABLE`] when set, else DiPlay's.
pub fn source_version() -> Result<String, SessionError> {
    source_version_in(&process)
}

pub fn source_version_in(environment: Environment<'_>) -> Result<String, SessionError> {
    let Some(value) = environment(SOURCE_VERSION_VARIABLE)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
    else {
        return Ok(CarPlayConfig::SOURCE_VERSION.to_owned());
    };
    if value
        .split('.')
        .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
    {
        Ok(value)
    } else {
        Err(SessionError::InvalidArgument(format!(
            "{SOURCE_VERSION_VARIABLE} must be numbers joined by dots, such as 320.17, not {value}"
        )))
    }
}

/// Whether the Bluetooth link declares route guidance: unless [`BOOTSTRAP_ROUTE_GUIDANCE_VARIABLE`] is 0.
pub fn bootstrap_route_guidance() -> Result<bool, SessionError> {
    switch_on(BOOTSTRAP_ROUTE_GUIDANCE_VARIABLE, &process)
}

/// Whether the identification declares 0x4300 and 0x4301: unless [`CARPLAY_AVAILABILITY_VARIABLE`] is 0.
pub fn car_play_availability() -> Result<bool, SessionError> {
    switch_on(CARPLAY_AVAILABILITY_VARIABLE, &process)
}

pub fn switch_on(variable: &str, environment: Environment<'_>) -> Result<bool, SessionError> {
    match environment(variable).as_deref().map(str::trim) {
        None | Some("" | "1") => Ok(true),
        Some("0") => Ok(false),
        Some(value) => Err(SessionError::InvalidArgument(format!(
            "{variable} must be 0 or 1, not {value}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with(variable: &'static str, value: &'static str) -> impl Fn(&str) -> Option<String> {
        move |name| (name == variable).then(|| value.to_owned())
    }

    #[test]
    fn the_source_version_is_the_variable_trimmed_or_diplays() {
        assert_eq!(
            source_version_in(&with(SOURCE_VERSION_VARIABLE, "320.17")).unwrap(),
            "320.17"
        );
        assert_eq!(
            source_version_in(&with(SOURCE_VERSION_VARIABLE, " 320.17 ")).unwrap(),
            "320.17"
        );
        assert_eq!(source_version_in(&with(SOURCE_VERSION_VARIABLE, "7")).unwrap(), "7");
        assert_eq!(
            source_version_in(&with(SOURCE_VERSION_VARIABLE, " ")).unwrap(),
            "950.7.1"
        );
        assert_eq!(source_version_in(&|_| None).unwrap(), "950.7.1");
    }

    #[test]
    fn a_source_version_that_is_not_numbers_joined_by_dots_is_refused() {
        for bad in ["320.", ".17", "320..17", "v320", "320.17a", "320 17", "٣٢٠"] {
            let error = source_version_in(&with(SOURCE_VERSION_VARIABLE, bad)).unwrap_err();
            assert!(
                matches!(&error, SessionError::InvalidArgument(message)
                    if message.starts_with("CHAIRPLAY_SOURCE_VERSION must be numbers joined by dots")),
                "{bad}: {error}"
            );
        }
    }

    #[test]
    fn a_switch_is_on_unless_it_is_0() {
        let variable = CARPLAY_AVAILABILITY_VARIABLE;
        assert!(switch_on(variable, &|_| None).unwrap());
        assert!(switch_on(variable, &with(variable, "")).unwrap());
        assert!(switch_on(variable, &with(variable, " 1 ")).unwrap());
        assert!(!switch_on(variable, &with(variable, "0")).unwrap());
        assert!(matches!(
            switch_on(variable, &with(variable, "yes")),
            Err(SessionError::InvalidArgument(message))
                if message == "CHAIRPLAY_CARPLAY_AVAILABILITY must be 0 or 1, not yes"
        ));
    }
}
