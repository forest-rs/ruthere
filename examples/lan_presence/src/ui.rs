// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Lightweight, zero-dependency ANSI terminal formatting helpers for
//! `lan_presence` (respecting `IsTerminal`, `NO_COLOR`, and `CLICOLOR_FORCE`).

use std::env;
use std::fmt::Write as _;
use std::io::{self, IsTerminal};
use std::ops::BitOr;

use ruthere::{Activity, Availability};

use crate::discovery::{CandidateEndpoint, SERVICE_TYPE};

pub(crate) const COLOR_RED: u8 = 31;
pub(crate) const COLOR_GREEN: u8 = 32;
pub(crate) const COLOR_YELLOW: u8 = 33;
pub(crate) const COLOR_BLUE: u8 = 34;
pub(crate) const COLOR_MAGENTA: u8 = 35;
pub(crate) const COLOR_CYAN: u8 = 36;
pub(crate) const COLOR_WHITE: u8 = 37;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct StyleFlags(u8);

impl StyleFlags {
    pub(crate) const NONE: Self = Self(0);
    pub(crate) const BOLD: Self = Self(1 << 0);
    pub(crate) const DIM: Self = Self(1 << 1);

    const fn contains(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }
}

impl BitOr for StyleFlags {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Ui {
    color: bool,
}

impl Ui {
    #[must_use]
    pub(crate) fn detect() -> Self {
        let forced = env::var_os("CLICOLOR_FORCE").is_some_and(|val| val != "0");
        let disabled = env::var_os("NO_COLOR").is_some();
        Self {
            color: !disabled && (forced || io::stdout().is_terminal()),
        }
    }

    pub(crate) fn banner(&self, icon: &str, title: &str) {
        println!(
            "{}",
            self.paint(&format!("{icon} {title}"), COLOR_CYAN, StyleFlags::BOLD)
        );
        println!(
            "{}",
            self.paint(
                "────────────────────────────────────────────────────────────",
                COLOR_CYAN,
                StyleFlags::DIM,
            )
        );
    }

    pub(crate) fn section(&self, icon: &str, title: &str) {
        println!();
        println!(
            "{}",
            self.paint(&format!("{icon} {title}"), COLOR_CYAN, StyleFlags::BOLD)
        );
    }

    pub(crate) fn item(&self, title: &str) {
        println!(
            "  {}",
            self.paint(&format!("• {title}"), COLOR_WHITE, StyleFlags::BOLD)
        );
    }

    pub(crate) fn kv(&self, label: &str, value: &str) {
        println!(
            "  {} {}",
            self.paint(&format!("{label:>24}:"), COLOR_WHITE, StyleFlags::DIM),
            value
        );
    }

    pub(crate) fn detail(&self, label: &str, value: &str) {
        println!(
            "    {} {}",
            self.paint(&format!("{label:>20}:"), COLOR_WHITE, StyleFlags::DIM),
            value
        );
    }

    #[must_use]
    pub(crate) fn badge(&self, label: &str, color: u8) -> String {
        self.paint(&format!("[{label}]"), color, StyleFlags::BOLD)
    }

    #[must_use]
    pub(crate) fn dim(&self, value: &str) -> String {
        self.paint(value, COLOR_WHITE, StyleFlags::DIM)
    }

    #[must_use]
    pub(crate) fn availability(&self, value: Option<Availability>) -> String {
        match value {
            Some(Availability::Available) => self.paint("available", COLOR_GREEN, StyleFlags::BOLD),
            Some(Availability::Busy) => self.paint("busy", COLOR_RED, StyleFlags::BOLD),
            Some(Availability::Away) => self.paint("away", COLOR_YELLOW, StyleFlags::BOLD),
            Some(Availability::Offline) => self.paint("offline", COLOR_WHITE, StyleFlags::DIM),
            Some(Availability::Unknown) => String::from("unknown"),
            None => self.dim("none"),
        }
    }

    #[must_use]
    pub(crate) fn activity(&self, value: Option<Activity>) -> String {
        match value {
            Some(Activity::Editing) => self.paint("editing", COLOR_MAGENTA, StyleFlags::BOLD),
            Some(Activity::Presenting) => self.paint("presenting", COLOR_BLUE, StyleFlags::BOLD),
            Some(Activity::Acting) => self.paint("acting", COLOR_CYAN, StyleFlags::BOLD),
            Some(Activity::Observing) => self.paint("observing", COLOR_GREEN, StyleFlags::NONE),
            Some(Activity::Navigating) => String::from("navigating"),
            Some(Activity::Idle) => self.dim("idle"),
            Some(Activity::Custom(code)) => {
                self.paint(&format!("custom({code})"), COLOR_YELLOW, StyleFlags::BOLD)
            }
            None => self.dim("none"),
        }
    }

    #[must_use]
    pub(crate) fn headline(
        &self,
        availability: Option<Availability>,
        activity: Option<Activity>,
    ) -> String {
        format!(
            "{} {} {}",
            self.availability(availability),
            self.dim("•"),
            self.activity(activity),
        )
    }

    /// Renders a discovered candidate list in a clean, scannable format.
    pub(crate) fn print_candidates(&self, candidates: &[CandidateEndpoint]) {
        if candidates.is_empty() {
            self.kv(
                "discovered",
                &format!(
                    "{}  no `{SERVICE_TYPE}` services found",
                    self.badge("NONE", COLOR_YELLOW)
                ),
            );
            return;
        }

        self.kv(
            "discovered",
            &format!("{} candidate service(s)", candidates.len()),
        );
        for candidate in candidates {
            let compat = if candidate.is_compatible() {
                self.badge("COMPATIBLE", COLOR_GREEN)
            } else {
                self.badge(
                    &format!("UNSUPPORTED v{}", candidate.protocol_version),
                    COLOR_RED,
                )
            };
            let trust = self.badge("UNTRUSTED", COLOR_YELLOW);
            self.item(&format!("{}  {compat}  {trust}", candidate.instance_name));
            self.detail(
                "endpoint",
                &format!(
                    "{}  {}",
                    candidate.preferred_url(),
                    self.dim(&format!(
                        "(host={}, via={})",
                        candidate.host, candidate.source
                    ))
                ),
            );
            let caps = if candidate.capabilities.is_empty() {
                self.dim("none")
            } else {
                candidate.capabilities.join(", ")
            };
            self.detail(
                "protocol",
                &format!(
                    "v{} • {}  {}",
                    candidate.protocol_version,
                    candidate.transport,
                    self.dim(&format!("caps=[{caps}]"))
                ),
            );
        }
    }

    #[must_use]
    pub(crate) fn paint(&self, value: &str, color: u8, flags: StyleFlags) -> String {
        if !self.color {
            return value.to_owned();
        }
        let mut codes = String::new();
        if flags.contains(StyleFlags::BOLD) {
            codes.push('1');
        }
        if flags.contains(StyleFlags::DIM) {
            if !codes.is_empty() {
                codes.push(';');
            }
            codes.push('2');
        }
        if !codes.is_empty() {
            codes.push(';');
        }
        let _ = write!(&mut codes, "{color}");
        format!("\u{1b}[{codes}m{value}\u{1b}[0m")
    }
}
