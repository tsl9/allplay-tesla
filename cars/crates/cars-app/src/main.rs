// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/Main.kt).

mod app;
mod cli;
mod config;
mod hud;
#[allow(dead_code)]
mod input;
mod instance;
mod logging;
mod phone_data;
mod screenshot;
mod stores;
mod wifi;
mod window;

use std::process::ExitCode;

use clap::Parser;

pub(crate) const ATTRIBUTION: &[&str] = &[
    "Licensed under the GNU General Public License, version 3 only.",
    "A port of ChairPlay by NumberOneBot (https://github.com/NumberOneBot/ChairPlay)",
    "and of DiPlay by shihabal3amri (https://github.com/shihabal3amri/DiPlay),",
    "which is based on xcertplay by shilapi (https://github.com/shilapi/xcertplay).",
    "Based on LIVI by Lasse Heitgres (https://github.com/f-io/LIVI)",
    "No Apple MFi key material is included.",
    "CarPlay, iPhone and AirPlay are trademarks of Apple Inc.; cars is not affiliated with Apple.",
];

fn main() -> ExitCode {
    let cli = cli::Cli::parse();
    if cli.version {
        print!("{}", cli::version_text());
        return ExitCode::SUCCESS;
    }
    if logging::init(cli.log_level)
        .and_then(|log_file| app::main(&cli, log_file))
        .inspect_err(|error| {
            tracing::error!("{error:#}");
            if !tracing::dispatcher::has_been_set() {
                eprintln!("cars: {error:#}");
            }
        })
        .is_ok()
    {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn attribution_names_every_upstream() {
        let text = super::ATTRIBUTION.join("\n");
        for name in [
            "ChairPlay",
            "NumberOneBot",
            "DiPlay",
            "shihabal3amri",
            "xcertplay",
            "shilapi",
            "LIVI",
            "Lasse Heitgres",
        ] {
            assert!(text.contains(name), "{name}");
        }
    }
}
