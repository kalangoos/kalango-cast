//! Tone and Chip (copied from the Kalango Mind app, know-app/src/vm.rs).
#![allow(dead_code)]

#[allow(unused_imports)]
use cast_core::tr;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Neutral,
    Ok,
    Warn,
    Error,
    Info,
    Accent,
    Muted,
}

impl Tone {
    pub fn class(self) -> &'static str {
        match self {
            Tone::Neutral => "neutral",
            Tone::Ok => "ok",
            Tone::Warn => "warn",
            Tone::Error => "error",
            Tone::Info => "info",
            Tone::Accent => "accent",
            Tone::Muted => "muted",
        }
    }
}

/// A small label with a border (Design System "Chips de estado").
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Chip {
    pub text: String,
    pub tone: Tone,
    pub icon: Option<&'static str>,
    pub tooltip: Option<String>,
}

#[allow(dead_code)]
impl Chip {
    pub fn new(text: impl Into<String>, tone: Tone) -> Self {
        Chip {
            text: text.into(),
            tone,
            icon: None,
            tooltip: None,
        }
    }
}
