//! Byte-exact Slint inputs. The desktop can apply a compiled palette without
//! looking up JSON keys or decoding individual colors on every refresh.
use crate::Object;

macro_rules! channels {
    ($($name:ident => $key:literal),+ $(,)?) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub struct Paint { $(pub $name: [u8; 4]),+ }

        impl Paint {
            pub const KEYS: &'static [&'static str] = &[$($key),+];

            pub(crate) fn compile(spec: &Object) -> Self {
                Self { $($name: argb(spec[$key].as_str().expect("verified color"))),+ }
            }

            pub(crate) fn emit(&self, code: &mut String) {
                use std::fmt::Write;
                code.push_str("Paint {\n");
                $(writeln!(code, "{}: {:?},", stringify!($name), self.$name).unwrap();)+
                code.push('}');
            }
        }
    }
}

channels! {
    window => "window", raised => "raised", sunken => "sunken", control => "control",
    hover => "hover", border => "border", rule => "rule", text => "text",
    chrome_text => "chromeText", muted => "mutedText", faint => "faintText",
    accent => "accent", focus => "focus", accent_text => "accentText",
    bubble => "bubble", success => "success", warning => "warning", danger => "danger",
    danger_surface => "dangerSurface", link => "link", selection => "selection",
    selected_text => "selectedText", shadow => "shadow", scrim => "scrim",
}

fn argb(hex: &str) -> [u8; 4] {
    let mut bytes = u32::from_str_radix(&hex[1..], 16)
        .expect("verified hex")
        .to_be_bytes();
    if hex.len() == 7 {
        bytes[0] = 255;
    }
    bytes
}
