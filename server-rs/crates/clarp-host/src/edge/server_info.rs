//! Who the Host is: `GET /server-info`, the start's progress, and the identity it pairs with.

use super::*;

pub(super) async fn server_info(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
) -> Json<Value> {
    let info = json!(identity(&app));
    let info = match principal {
        Principal::Device {
            scope: Scope::Limited,
            ..
        } => clarp_kernel::devices::limited_server_info(info),
        _ => info,
    };
    Json(info)
}

/// `GET /host/start`, this Host's own and the administrator's only: how its start went. How many
/// agents it has, how many are still being opened and how many could not be (their logs stay
/// as they were), and how many records of each kind it keeps and could not read
/// (`kept.rs`). Not the reference's `/server-info` or `/status`, which keep their shape in every
/// state: this is not zero for a moment at every start.
pub(super) async fn host_start(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
) -> Result<Json<Value>, ApiError> {
    if !matches!(principal, Principal::Administrator | Principal::Tools) {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "administrator only"));
    }
    let directory = app.fleet.directory();
    let all = directory.members.iter().chain(directory.janitors.iter());
    let (mut agents, mut opening, mut broken) = (0_u64, 0_u64, 0_u64);
    for member in all {
        agents += 1;
        match member.agent.view().broken.as_deref() {
            None => {}
            Some(crate::agent::OPENING) => opening += 1,
            Some(_) => broken += 1,
        }
    }
    Ok(Json(json!({
        // Which run of the Host answers, and how far its start has come (issue 935): an
        // installer holds an install good only once the run it saw answer says `started`.
        "instance": app.hub.epoch(), "stage": app.start.stage().word(),
        "agents": agents, "opening": opening, "broken": broken,
        "left_out": app.fleet.left_out().counts(),
        "not_run": app.fleet.left_out().not_run_counts(),
        "judged_when_read": crate::kept::judged_when_read(),
    })))
}

/// Who this Host is: what `GET /server-info` answers and what a pairing hands the new device.
pub(crate) fn identity(app: &App) -> ServerInfo {
    let bundle = app.org.bundle();
    let effective = crate::config::EffectiveGateway::resolve(&app.config.gateway, bundle.as_ref());
    ServerInfo {
        server_id: app.server_id.clone(),
        previous_server_ids: app.previous_server_ids.clone(),
        name: app.config.name.clone(),
        deployment_mode: "native".to_string(),
        host_mode: Some(effective.host_mode.as_str().to_string()),
        managed_org_name: effective.managed_org_name.clone(),
        routing_profiles: Some(effective.wire_profiles()),
        // What an installer stamped this installation with; a Host run from a build has none.
        version: app.config.deployed_version.clone(),
        image_version: Some(std::env::var("CLARP_IMAGE_VERSION").unwrap_or_default()),
        default_cwd: app.config.default_cwd.display().to_string(),
        clarp_version: VERSION.to_string(),
        min_app_version: "1.0".to_string(),
        capabilities: Capabilities {
            version: 1,
            hotseat_providers: crate::seats::providers(app),
            features: features(app)
                .map(|(feature, _)| (*feature).to_string())
                .collect(),
        },
        modules: Some(app.features.modules_manifest()),
        contract: Contract {
            host: HOST_CONTRACT,
            min_ios: MIN_IOS_CONTRACT,
            min_android: Some(1),
            features: features(app)
                .map(|(feature, introduced)| ((*feature).to_string(), *introduced))
                .collect(),
        },
        // Nobody said which app is asking, so nothing is known of whether it fits.
        client: Some(ClientCompatibility {
            status: Compatibility::Unknown,
            platform: Some(String::new()),
            build: Some(String::new()),
            contract: Some(0),
            reason: Some(String::new()),
        }),
        local_connection: Some(LocalConnection {
            enabled: false,
            port: None,
            certificate_sha256: None,
            urls: None,
            service_type: None,
        }),
    }
}
