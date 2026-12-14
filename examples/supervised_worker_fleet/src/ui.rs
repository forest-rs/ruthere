// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Lightweight, zero-dependency ANSI terminal formatting helpers for
//! `supervised_worker_fleet`.

use std::env;
use std::fmt::Write as _;
use std::io::{self, IsTerminal};
use std::ops::BitOr;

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

    pub(crate) fn badge(&self, label: &str, color: u8) -> String {
        self.paint(&format!("[{label}]"), color, StyleFlags::BOLD)
    }

    pub(crate) fn dim(&self, value: &str) -> String {
        self.paint(value, COLOR_WHITE, StyleFlags::DIM)
    }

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
