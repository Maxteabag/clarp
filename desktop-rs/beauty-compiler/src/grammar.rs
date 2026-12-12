//! Physical limits shared by generated themes and user imports.
use serde::Deserialize;

macro_rules! vocabulary {
    ($ty:ident: $($variant:ident => $value:literal),+) => {
        #[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
        pub enum $ty { $(#[serde(rename=$value)] $variant),+ }
        impl $ty {
            pub const fn token(self) -> &'static str {
                match self { $(Self::$variant => $value),+ }
            }
        }
    };
}
vocabulary!(Material: Flat => "flat", Lifted => "lifted", Recessed => "recessed", Glass => "glass");
vocabulary!(Rhythm: Compact => "compact", Regular => "regular", Airy => "airy");
vocabulary!(Stream: Log => "log", Editorial => "editorial", Bubble => "bubble");
vocabulary!(Avatar: Round => "round", Soft => "soft", Tile => "tile");
vocabulary!(Chrome: Sans => "sans", Serif => "serif", Mono => "mono");

#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Grammar {
    pub material: Material,
    pub rhythm: Rhythm,
    pub stream: Stream,
    pub chrome: Chrome,
    pub avatar: Avatar,
    pub weight: u16,
    pub tracking: f64,
    pub stroke: u8,
    pub inset: u8,
    pub inner: u8,
    pub duration: u16,
    pub damping: f64,
    pub ratio: f64,
    pub leading: f64,
    pub ui_leading: f64,
    pub target: u8,
}

impl Grammar {
    pub fn duration_ms(self, reduced: bool) -> u16 {
        if reduced { 0 } else { self.duration }
    }

    pub fn validate(self, radius: u64) -> Result<(), String> {
        for (key, value, min, max) in [
            ("weight", f64::from(self.weight), 500., 800.),
            ("tracking", self.tracking, -0.5, 1.),
            ("stroke", f64::from(self.stroke), 1., 2.),
            ("duration", f64::from(self.duration), 80., 400.),
            ("damping", self.damping, 0.8, 1.2),
            ("ratio", self.ratio, 1.125, 1.333),
            ("leading", self.leading, 1.35, 1.6),
            ("uiLeading", self.ui_leading, 1.2, 1.4),
        ] {
            if !(min..=max).contains(&value) {
                return Err(format!("grammar.{key} is {value}, expected {min}..={max}"));
            }
        }
        for (key, px, min, max) in [
            ("inner", self.inner, 0, 16),
            ("inset", self.inset, 0, 8),
            ("target", self.target, 32, 48),
        ] {
            if !(min..=max).contains(&px) || px % 2 != 0 {
                return Err(format!(
                    "grammar.{key} is {px}px, expected even {min}..={max}px"
                ));
            }
        }
        let outer = self.inner + self.inset;
        if radius != u64::from(outer) {
            return Err(format!(
                "radius {radius}px must equal inner {} + inset {} = {outer}px",
                self.inner, self.inset
            ));
        }
        self.prove_row()
    }

    /// The compact rail has a single centered target. In a labelled row the
    /// two end targets reserve their own width first and the title elides.
    /// Both bounds are affine on each side of the breakpoints, so the
    /// smallest width and largest scale prove every interior point too.
    fn prove_row(self) -> Result<(), String> {
        let target = f64::from(self.target);
        let pad = f64::from(self.inset);
        let line = (14. * 1.5 * self.ui_leading).ceil();
        if line > target {
            return Err(format!(
                "UI line {line}px exceeds target {target}px at 150%"
            ));
        }
        for (mode, width, controls, title) in [
            ("rail", 64., 1., 0.),
            ("narrow", 200., 2., 64.),
            ("wide", 300., 3., 96.),
        ] {
            let needed = controls * target + (controls + 1.) * pad + title;
            if needed > width {
                return Err(format!(
                    "{mode} row needs {needed}px at 150%, available {width}px"
                ));
            }
        }
        Ok(())
    }
}
