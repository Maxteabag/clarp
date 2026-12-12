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

    /// Scale the base message gap before snapping it to the preference's grid.
    pub fn stream_spacing_factor(self) -> f64 {
        let density = match self.rhythm {
            Rhythm::Compact => 0.75,
            Rhythm::Regular => 1.0,
            Rhythm::Airy => 1.35,
        };
        let spacing = match self.stream {
            Stream::Log => 0.5,
            Stream::Bubble => 0.85,
            Stream::Editorial => 1.15,
        };
        density * spacing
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

    /// In sidebar.slint, the compact header and the optional filter share
    /// a row. Padding is 8 on each end and the gap is 6. Scope buttons
    /// have a 24px minimum and switch to icons before their labels elide.
    /// Width is tightest at each mode's left endpoint. Vertical demand
    /// increases monotonically with Look.unit over 0.85 through 1.5.
    fn prove_row(self) -> Result<(), String> {
        let target = f64::from(self.target);
        let line = (11. * 1.5 * self.ratio * self.ui_leading).ceil();
        let needed = line + 2. * f64::from(self.stroke) + 2.;
        if needed > target {
            return Err(format!(
                "SectionHeader needs {needed}px at 150%, grammar.target is {target}px"
            ));
        }
        for (mode, width) in [("compact", 120.), ("narrow", 180.), ("wide", 300.)] {
            let primary = width - 2. * 8. - 6. - target;
            // Outer list padding plus the widest inset in either keyboard mode.
            let inset = if width < 180. { 4. + 2. } else { 8. + 10. };
            let scope = (width - 2. * inset - 2. * 2. - 3. * 2.) / 4.;
            if primary < target || scope < 24. {
                return Err(format!(
                    "{mode} sidebar leaves {primary}px for New chat and {scope}px per filter"
                ));
            }
        }
        Ok(())
    }
}
