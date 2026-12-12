//! Voice audition previews (catalogue, narration, and ad-hoc text) and cache serving.

use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::Path as FilePath;
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use clarp_kernel::media::{self, Part};
use clarp_kernel::said::{self, Who};
use clarp_speech::speak::Mute;
use toml::Table;
use super::profile::resolved_voice;
use super::serve::{answer, chunked_body, no_such_part, part_of, read_from_open};
use super::{CHUNK, CLOUD_SPEECH_OFF, Mouth, SpeechUse};
use crate::owner;

impl Mouth {
    pub(crate) async fn legacy_preview(
        &self,
        session: &str,
        voice: &str,
        text: &str,
        allow_managed: bool,
    ) -> Result<String, String> {
        let directory = self.fleet.directory();
        let owners = self.owners_shared(&directory);
        let provider = owner::voices(&owners).provider;
        if provider == super::central::ENGINE && !allow_managed {
            return Err("audio_central_forbidden".into());
        }
        if provider == "none" {
            return Err("server audio is disabled: no voice provider".into());
        }
        // A text played for an agent whose words stay off the cloud is not sent to be spoken.
        let kept_off = directory
            .named(session)
            .is_some_and(|member| !member.record.speaks_to_cloud());
        if kept_off {
            return Err(CLOUD_SPEECH_OFF.into());
        }
        let preview = self
            .preview_with(&owners, &provider, voice, text, Audition::Text(session))
            .await?;
        let Preview::Temporary(bytes) = preview else {
            return Err("text preview unexpectedly cached".into());
        };
        let (_, name, path, mut clip) = self.new_clip(session).map_err(|e| e.to_string())?;
        let write = tokio::task::spawn_blocking(move || {
            clip.write_all(&bytes).inspect_err(|_| {
                let _ = std::fs::remove_file(&path);
            })
        })
        .await
        .map_err(|_| "preview writer ended".to_string())?;
        write.map_err(|e| e.to_string())?;
        self.hub.publish(
            clarp_voice::herald::legacy_preview_audio_event(&name, session),
            self.now_ms(),
        );
        Ok(name)
    }
    /// Only the requested voice can populate its cache. When another voice
    /// answers we return the bytes to the requesting client for this play.
    pub(crate) async fn preview_with(
        &self,
        owners: &Table,
        provider: &str,
        voice: &str,
        text: &str,
        audition: Audition<'_>,
    ) -> Result<Preview, String> {
        let (name, session) = match audition {
            Audition::Catalogue(key) | Audition::Narration(key) => (Some(key), ""),
            Audition::Text(session) => (None, session),
        };

        let voices = owner::voices(owners);
        let directory = self.fleet.directory();
        let persona = if matches!(audition, Audition::Narration(_)) {
            clarp_kernel::controller_narration::PERSONA
        } else {
            directory
                .named(session)
                .map_or("", |m| m.record.persona.as_str())
        };
        let who = Who {
            agent_id: directory
                .named(session)
                .map_or("", |m| m.record.agent_id.as_str()),
            name: persona,
            persona,
            session,
        };
        let cartesia = (provider == said::CARTESIA || voices.fallback == said::CARTESIA)
            .then(|| self.cartesia_language(&directory, who, &owner::cartesia_model(owners)));

        let cache_filename = name.map(|key| {
            clarp_voice::preview::preview_cache_filename(
                key,
                matches!(audition, Audition::Narration(_)),
                provider,
                cartesia.as_ref().map(|language| language.code),
            )
        });
        let _lock = if let Some(name) = name {
            let bucket =
                clarp_voice::preview::preview_lock_bucket(name, self.preview_locks.len());
            Some(self.preview_locks[bucket].lock().await)
        } else {
            None
        };
        let (directory_handle, file) = if let Some(cache_filename) = cache_filename {
            let previews = self.previews.clone();
            let owner_uid = nix::unistd::geteuid().as_raw();
            let probed = tokio::task::spawn_blocking(move || {
                let dir = match crate::files::open(&previews, true) {
                    Ok(dir) => dir,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        std::fs::DirBuilder::new()
                            .recursive(true)
                            .mode(0o700)
                            .create(&previews)
                            .map_err(|e| {
                                if previews.is_symlink() {
                                    "preview cache unavailable".to_string()
                                } else {
                                    e.to_string()
                                }
                            })?;
                        crate::files::open(&previews, true)
                            .map_err(|_| "preview cache unavailable".to_string())?
                    }
                    Err(_) => return Err("preview cache unavailable".to_string()),
                };
                let file = crate::files::beneath(&dir, &cache_filename);
                if let Some(hit) = preview_hit(&file, owner_uid) {
                    let hit = match hit {
                        Preview::Cached(opened, total) if total <= CHUNK as u64 => {
                            if let Ok(len) = usize::try_from(total)
                                && let Ok(bytes) = read_from_open(&opened, 0, len)
                                && bytes.len() == len
                            {
                                Preview::Temporary(Bytes::from(bytes))
                            } else {
                                Preview::Cached(opened, total)
                            }
                        }
                        other => other,
                    };
                    return Ok((Some(dir), Some(file), Some(hit)));
                }
                Ok((Some(dir), Some(file), None))
            })
            .await
            .map_err(|_| "preview cache thread ended".to_string())??;
            if let Some(hit) = probed.2 {
                return Ok(hit);
            }
            (probed.0, probed.1)
        } else {
            (None, None)
        };
        let primary = if provider == super::central::ENGINE {
            if self.central.model() != Some(voice) {
                return Err("audio_central_invalid_voice".into());
            }
            if !self.central.available() {
                return Err("audio_central_unavailable".into());
            }
            self.central.speaker(format!("preview:{session}"))
        } else {
            self.engine(
                owners,
                provider,
                if name.is_none() {
                    SpeechUse::TextPreview
                } else {
                    SpeechUse::VoicePreview
                },
                cartesia.clone(),
            )
            .ok_or_else(|| format!("no engine named {provider} is built"))?
        };
        let route = said::Route {
            provider: provider.into(),
            voice: (name.is_some() || provider == "google").then(|| voice.to_string()),
            fallback: voices.fallback.clone(),
        };
        let resolve =
            |engine: &str| resolved_voice(owners, &voices, who, Some(voice), &route, engine);
        let fallback = route.fallback.as_str();
        let fallback = if provider != super::central::ENGINE
            && fallback != super::central::ENGINE
            && fallback != provider
            && fallback != "none"
            && !fallback.is_empty()
            && self.has_key(fallback, owners)
        {
            let chosen = resolve(fallback);
            self.engine(
                owners,
                fallback,
                if name.is_none() && matches!(provider, "cartesia" | "elevenlabs") {
                    SpeechUse::TextPreview
                } else {
                    SpeechUse::Turn
                },
                cartesia,
            )
            .zip(chosen)
        } else {
            None
        };
        let voice = if provider == super::central::ENGINE {
            voice.to_owned()
        } else {
            resolve(provider).unwrap_or_default()
        };
        let direct = name.is_some();
        let text = text.to_string();
        let _slot = self.at_once.acquire().await;
        tokio::task::spawn_blocking(move || {
            let mut bytes = Vec::new();
            let line = clarp_speech::speak::Line {
                text: &text,
                voice: &voice,
            };
            let mut collect = |part: &[u8]| bytes.extend_from_slice(part);
            let result = if direct {
                primary.speak(line, &mut collect)
            } else {
                primary.speak_turn(line, &mut collect)
            };
            if let Err(error) = result {
                let why = match error {
                    Mute::Unavailable(why) | Mute::Failed { why, .. } => why,
                };
                if clarp_voice::preview::should_try_preview_fallback(&why)
                    && let Some((engine, voice)) = fallback
                {
                    bytes.clear();
                    if engine
                        .speak_turn(
                            clarp_speech::speak::Line {
                                text: &text,
                                voice: &voice,
                            },
                            &mut |part| bytes.extend_from_slice(part),
                        )
                        .is_ok()
                    {
                        return Ok(Preview::Temporary(Bytes::from(bytes)));
                    }
                }
                return Err(why);
            }
            let Some(file) = file else {
                return Ok(Preview::Temporary(Bytes::from(bytes)));
            };
            // The file and its staging name are relative to the directory opened for this fill.
            let _directory = directory_handle;
            let part = file.with_extension(format!("{}.part", crate::ids::hex(4)));
            let mut made = std::fs::OpenOptions::new()
                .mode(0o600)
                .create_new(true)
                .write(true)
                .open(&part)
                .map_err(|e| e.to_string())?;
            if let Err(e) = made
                .write_all(&bytes)
                .and_then(|()| std::fs::rename(&part, &file))
            {
                let _ = std::fs::remove_file(part);
                return Err(e.to_string());
            }
            Ok(Preview::Temporary(Bytes::from(bytes)))
        })
        .await
        .map_err(|_| "speech engine thread ended".to_string())?
    }
}

pub(crate) enum Audition<'a> {
    Catalogue(&'a str),
    Narration(&'a str),
    Text(&'a str),
}

pub(crate) enum Preview {
    Cached(std::fs::File, u64),
    Temporary(Bytes),
}

// Keep the checked file open until the response is read, even if its name is replaced.
pub(super) fn preview_hit(path: &FilePath, owner: u32) -> Option<Preview> {
    let file = crate::files::open(path, false).ok()?;
    let meta = file.metadata().ok()?;
    (meta.is_file() && meta.uid() == owner).then(|| Preview::Cached(file, meta.len()))
}

impl Preview {
    pub fn send(self, range: &str) -> Response {
        self.send_inner(range, None, None)
    }

    pub(crate) fn send_tagged(self, range: &str, etag: &str, cache_control: &str) -> Response {
        self.send_inner(range, Some(etag), Some(cache_control))
    }

    fn send_inner(self, range: &str, etag: Option<&str>, cache_control: Option<&str>) -> Response {
        let mut response = match self {
            Self::Cached(file, total) => {
                let part = media::byte_range(range, total);
                if matches!(part, Part::Missing) {
                    return no_such_part(&total.to_string(), true);
                }
                let file = Arc::new(file);
                part_of(
                    "audio/mpeg",
                    part,
                    total,
                    &total.to_string(),
                    |first, length| {
                        chunked_body(first, length, move |at, most| {
                            read_from_open(&file, at, most)
                        })
                    },
                )
            }
            Self::Temporary(bytes) => {
                let total = bytes.len() as u64;
                let part = media::byte_range(range, total);
                let mut headers = vec![
                    (header::CONTENT_TYPE, "audio/mpeg".into()),
                    (header::ACCEPT_RANGES, "bytes".into()),
                ];
                let (status, body) = match part {
                    Part::Missing => return no_such_part(&total.to_string(), true),
                    Part::Whole => (StatusCode::OK, bytes),
                    Part::Bytes { first, last } => {
                        headers.push((
                            header::CONTENT_RANGE,
                            format!("bytes {first}-{last}/{total}"),
                        ));
                        (
                            StatusCode::PARTIAL_CONTENT,
                            bytes.slice(first as usize..=last as usize),
                        )
                    }
                };
                headers.push((header::CONTENT_LENGTH, body.len().to_string()));
                answer(status, headers, Body::from(body))
            }
        };
        if let Some(tag) = etag
            && let Ok(value) = HeaderValue::from_str(&format!("\"{tag}\""))
        {
            response.headers_mut().insert(header::ETAG, value);
        }
        if let Some(cc) = cache_control
            && let Ok(value) = HeaderValue::from_str(cc)
        {
            response.headers_mut().insert(header::CACHE_CONTROL, value);
        }
        response
    }
}

pub(crate) fn preview_not_modified(tag: &str, cache_control: &'static str) -> Response {
    let mut response = StatusCode::NOT_MODIFIED.into_response();
    let headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(&format!("\"{tag}\"")) {
        headers.insert(header::ETAG, value);
    }
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(cache_control),
    );
    response
}
