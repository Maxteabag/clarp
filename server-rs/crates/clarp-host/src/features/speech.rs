//! What Voice, Calls and Meetings share: parts each needs once, whichever of them are on.
//!
//! - [`GENERATION`]: the listen-first generation of this Host's data, made before any store is
//!   opened, for Calls and Voice.
//! - [`SPEECH`]: the voices' names read before the core reads the agents' voices, and the
//!   transcription staging a stopped download left behind swept every hour, for Voice, Calls
//!   and Meetings.
//!
//! When none of the features that declare a part is on, the part does nothing at all: no
//! generation is made, no voice name is read, no sweep runs.

use super::{FeatureBuild, FeatureContext, SharedPart};
use futures_util::future::BoxFuture;

/// The key of [`GENERATION`].
pub const GENERATION_KEY: &str = "listen-first-generation";

/// The key of [`SPEECH`].
pub const SPEECH_KEY: &str = "speech";

/// The listen-first generation (`calls::generation`), made once before the stores open.
pub static GENERATION: Generation = Generation;

/// The speech the speaking features speak and hear with.
pub static SPEECH: Speech = Speech;

pub struct Generation;

impl SharedPart for Generation {
    fn key(&self) -> &'static str {
        GENERATION_KEY
    }

    fn prepare(&self, build: &FeatureBuild<'_>) {
        if let Err(reason) = crate::calls::generation::bootstrap(&build.config.data_dir) {
            eprintln!(
                "clarp-host: listen-first generation unavailable ({})",
                reason.kind()
            );
        }
    }
}

pub struct Speech;

impl SharedPart for Speech {
    fn key(&self) -> &'static str {
        SPEECH_KEY
    }

    fn at_door<'a>(&'a self, ctx: &'a FeatureContext<'a>) -> BoxFuture<'a, ()> {
        Box::pin(async move { ctx.app.mouth.start_voice_names().await })
    }

    fn start_workers(&self, ctx: &FeatureContext<'_>) {
        let staging = ctx.app.clone();
        tokio::spawn(async move {
            let hour = std::time::Duration::from_secs(3600);
            let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + hour, hour);
            loop {
                tick.tick().await;
                if staging
                    .ears
                    .sweep_model_staging(&staging.fleet)
                    .await
                    .is_err()
                {
                    eprintln!("clarp-host: could not sweep orphaned transcription staging");
                }
            }
        });
    }
}
