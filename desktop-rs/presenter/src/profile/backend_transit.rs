// i18n-screen: profile

use clarp_core::tr;
use clarp_core::transit::{self, Step};

use crate::ports::ProfileDataPort;
use super::navigation::text_value;
use super::{BackendRowVm, TransitChoiceVm};

/// The chat header's "Moving to …" while the agent changes backend,
/// the words the profile's Backend row shows; empty otherwise.
pub fn moving_line(
    port: &(impl ProfileDataPort + ?Sized),
    session: &str,
    backend: &str,
    model: &str,
) -> String {
    let row = project_backend_row(port, session, &port.chat_name(session), backend, model);
    if row.moving {
        row.detail
    } else {
        String::new()
    }
}

/// The Backend row and its picker, from the agent's roster row, its flow and
/// the options the Host offered it. Nothing without the feature.
pub fn project_backend_row(
    port: &(impl ProfileDataPort + ?Sized),
    session: &str,
    name: &str,
    backend: &str,
    model: &str,
) -> BackendRowVm {
    if !port.transit_offered(session) {
        return BackendRowVm::default();
    }
    let options = port.transit_options(session);
    let flow = port.transit_flow(session);
    let backend_label = |id: &str| -> String {
        clarp_core::catalog::antigravity_label(id)
            .map(str::to_owned)
            .or_else(|| {
                options
                    .backends
                    .iter()
                    .find(|b| b.id == id)
                    .map(|b| b.label.clone())
            })
            .or_else(|| {
                port.backend_options()
                    .iter()
                    .find(|o| text_value(o, "id") == id)
                    .map(|o| text_value(o, "label"))
            })
            .filter(|l| !l.is_empty())
            .unwrap_or_else(|| clarp_core::protocol::backend_name(id).to_owned())
    };
    let model_label = |backend: &str, id: &str| -> String {
        if id.is_empty() {
            return String::new();
        }
        options
            .backends
            .iter()
            .find(|b| b.id == backend)
            .and_then(|b| b.models.iter().find(|m| m.id == id).map(|m| m.label.clone()))
            .or_else(|| {
                port.models_for_backend(backend)
                    .iter()
                    .find(|m| text_value(m, "id") == id)
                    .map(|m| text_value(m, "label"))
            })
            .filter(|l| !l.is_empty())
            .unwrap_or_else(|| id.to_owned())
    };
    let blocked = port.transit_blocked(session);
    let mut row = BackendRowVm {
        shown: true,
        value: backend_label(backend),
        ..BackendRowVm::default()
    };
    match &flow.step {
        Step::Moving {
            backend: target,
            phase,
            ..
        } => {
            row.moving = true;
            let target_model = model_label(target, &flow.target_model);
            // i18n: agent profile, Backend row while the model changes, in place of a model's name ("Switching to the default model…")
            let shown_model = if target_model.is_empty() {
                // i18n: Agent profile model change, description referring to the provider's default model in a sentence
                tr!("the default model")
            } else {
                target_model
            };
            row.detail =
                transit::progress(&backend_label(target), &shown_model, target == backend, *phase);
        }
        _ if blocked => row.detail = transit::turn_blocked(),
        Step::Failed { reason, .. } => {
            row.detail = reason.clone();
            row.failed = true;
        }
        _ => {}
    }
    row.enabled = !blocked && !row.moving;
    let picker = &mut row.picker;
    picker.loading = options.loading;
    picker.error = options.error.clone();
    match &flow.step {
        Step::Picking => {
            picker.step = "backends";
            picker.title = transit::row_title();
            picker.choices = options
                .choices()
                .map(|b| TransitChoiceVm {
                    id: b.id.clone(),
                    label: b.label.clone(),
                    detail: b.reason.clone(),
                    enabled: b.available,
                    current: b.id == backend,
                })
                .collect();
        }
        Step::Model { backend: chosen } => {
            picker.step = "models";
            // i18n: agent profile, Backend picker title on the model step; {} is the backend's name ("Claude · Model")
            picker.title = tr!("{} · Model", backend_label(chosen));
            let models = options
                .backends
                .iter()
                .find(|b| b.id == *chosen)
                .map(|b| b.models.clone())
                .unwrap_or_default();
            let current = |id: &str| chosen == backend && id == model;
            picker.choices = if models.is_empty() {
                vec![TransitChoiceVm {
                    id: String::new(),
                    label: transit::default_mark(),
                    detail: String::new(),
                    enabled: !current(""),
                    current: current(""),
                }]
            } else {
                models
                    .iter()
                    .map(|m| TransitChoiceVm {
                        id: m.id.clone(),
                        label: m.label.clone(),
                        detail: if m.default {
                            transit::default_mark()
                        } else {
                            String::new()
                        },
                        enabled: !current(&m.id),
                        current: current(&m.id),
                    })
                    .collect()
            };
        }
        Step::Confirming {
            backend: chosen,
            model: target,
        } => {
            picker.step = "confirm";
            let label = model_label(chosen, target);
            // i18n: agent profile, confirmation title, in place of a model's name ("Switch Theo to default model?")
            let label = if label.is_empty() {
                // i18n: Agent profile model change, short label for the default model choice
                tr!("default model")
            } else {
                label
            };
            if chosen == backend {
                picker.title = transit::switch_title(name, &label);
                picker.body = transit::switch_body();
            } else {
                picker.title = transit::confirm_title(name, &backend_label(chosen), &label);
                picker.body = transit::confirm_body(port.transit_carries_tools(session));
            }
        }
        _ => {}
    }
    row
}

