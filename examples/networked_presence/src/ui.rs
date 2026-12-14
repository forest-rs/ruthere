// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Lightweight, zero-dependency ANSI terminal formatting helpers for the
//! `networked_presence` walkthrough.

use std::env;
use std::fmt::Write as _;
use std::io::{self, IsTerminal};
use std::ops::BitOr;

use ruthere::{Activity, Availability};

pub(crate) const COLOR_RED: u8 = 31;
pub(crate) const COLOR_GREEN: u8 = 32;
pub(crate) const COLOR_YELLOW: u8 = 33;
pub(crate) const COLOR_BLUE: u8 = 34;
pub(crate) const COLOR_MAGENTA: u8 = 35;
pub(crate) const COLOR_CYAN: u8 = 36;
pub(crate) const COLOR_WHITE: u8 = 37;

/// Bitflags controlling bold and dim ANSI text attributes.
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

/// Terminal presentation helper matching `basic_presence_flow` and
/// `watcher_presence_flow`, respecting `NO_COLOR`, `CLICOLOR_FORCE`, and TTY
/// detection.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Ui {
    color: bool,
}

impl Ui {
    /// Detects whether ANSI colors should be emitted for stdout.
    #[must_use]
    pub(crate) fn detect() -> Self {
        let forced = env::var_os("CLICOLOR_FORCE").is_some_and(|val| val != "0");
        let disabled = env::var_os("NO_COLOR").is_some();
        Self {
            color: !disabled && (forced || io::stdout().is_terminal()),
        }
    }

    /// Prints the top-level walkthrough banner with a subtle divider.
    pub(crate) fn banner(&self, icon: &str, title: &str) {
        let heading = format!("{icon} {title}");
        println!("{}", self.paint(&heading, COLOR_CYAN, StyleFlags::BOLD));
        println!(
            "{}",
            self.paint(
                "────────────────────────────────────────────────────────────",
                COLOR_CYAN,
                StyleFlags::DIM,
            )
        );
    }

    /// Prints a section header preceded by a blank line.
    pub(crate) fn section(&self, icon: &str, title: &str) {
        println!();
        println!(
            "{}",
            self.paint(&format!("{icon} {title}"), COLOR_CYAN, StyleFlags::BOLD)
        );
    }

    /// Prints a bold bullet item.
    pub(crate) fn item(&self, title: &str) {
        println!(
            "  {}",
            self.paint(&format!("• {title}"), COLOR_WHITE, StyleFlags::BOLD)
        );
    }

    /// Prints a right-aligned top-level key-value row.
    pub(crate) fn kv(&self, label: &str, value: &str) {
        println!(
            "  {} {}",
            self.paint(&format!("{label:>24}:"), COLOR_WHITE, StyleFlags::DIM),
            value
        );
    }

    /// Prints a right-aligned indented detail row beneath an item.
    pub(crate) fn detail(&self, label: &str, value: &str) {
        println!(
            "    {} {}",
            self.paint(&format!("{label:>20}:"), COLOR_WHITE, StyleFlags::DIM),
            value
        );
    }

    /// Formats a compact bold colored badge (`[LABEL]`).
    #[must_use]
    pub(crate) fn badge(&self, label: &str, color: u8) -> String {
        self.paint(&format!("[{label}]"), color, StyleFlags::BOLD)
    }

    /// Formats a dimmed auxiliary note.
    #[must_use]
    pub(crate) fn dim(&self, value: &str) -> String {
        self.paint(value, COLOR_WHITE, StyleFlags::DIM)
    }

    /// Formats a visibility label in blue.
    #[must_use]
    pub(crate) fn visibility(&self, label: &str) -> String {
        self.paint(label, COLOR_BLUE, StyleFlags::BOLD)
    }

    /// Formats a built-in [`Availability`] value with semantic color.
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

    /// Formats a built-in [`Activity`] value with semantic color.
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

    /// Formats a combined `availability • activity` headline.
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

    /// Wraps `value` in ANSI SGR escape sequences when color output is enabled.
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
