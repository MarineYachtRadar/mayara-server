use axum::{
    Error, Json,
    extract::{self, ConnectInfo, Path, Query, State},
    response::{IntoResponse, Response},
    routing::get,
};
use futures::SinkExt;
use http::StatusCode;
use hyper;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::str::FromStr;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    net::Ipv4Addr,
    time::{SystemTime, UNIX_EPOCH},
};
use strum::EnumCount;
use tokio::sync::{
    broadcast::{self},
    mpsc,
};
use utoipa::OpenApi;
use utoipa::ToSchema;
use utoipa_swagger_ui::{Config as SwaggerConfig, SwaggerUi};

use crate::web::{signalk::diagnostics, spokes_handler};

use super::super::{Client, Message, Web, WebSocket, WebSocketUpgrade};
use mayara::{
    Brand, Expectation, InterfaceApi, NetworkCheck,
    config::{Consent, KnownRadar, SettingsStorage},
    course::RouteFetchError,
    navdata,
    radar::{
        GeoPosition, Legend, RadarError, RadarInfo, SharedRadars,
        settings::{BareControlValue, Control, ControlId, ControlValue, RadarControlValue},
        target::{ArpaTargetApi, MarpaRequest, TrackerCommand},
    },
    stream::{ActiveSubscriptions, Desubscription, SignalKDelta, Subscribe, Subscription},
    telemetry::{self, RadarIdentity},
};

const PROVIDER: &str = mayara::PACKAGE;
const VERSION: &str = mayara::VERSION;
pub(crate) const BASE_URI: &str = "/signalk/v2/api/vessels/self/radars";
pub(crate) const CONTROL_URI: &str = "/signalk/v1/stream";
pub(crate) const SPOKES_URI: &str = "/signalk/v2/api/vessels/self/radars/{id}/spokes"; // plus radar_id
const OPENAPI_URI: &str = "/signalk/v2/api/vessels/self/radars/resources/openapi.json";
const RADAR_URI: &str = "/signalk/v2/api/vessels/self/radars/{radar_id}";
const RADAR_CAPABILITIES_URI: &str = "/signalk/v2/api/vessels/self/radars/{radar_id}/capabilities";
const INTERFACES_URI: &str = "/signalk/v2/api/vessels/self/radars/interfaces";
const STATUS_URI: &str = "/signalk/v2/api/vessels/self/radars/status";
const NETWORK_CHECK_URI: &str = "/signalk/v2/api/vessels/self/radars/network-check/{expectation}";
const TELEMETRY_URI: &str = "/signalk/v2/api/vessels/self/radars/telemetry";
const RADAR_CONTROLS_URI: &str = "/signalk/v2/api/vessels/self/radars/{radar_id}/controls";
const RADAR_CONTROL_URI: &str =
    "/signalk/v2/api/vessels/self/radars/{radar_id}/controls/{control_id}";
const RADAR_TARGETS_URI: &str = "/signalk/v2/api/vessels/self/radars/{radar_id}/targets";
const ROUTE_URI: &str = "/signalk/v2/api/resources/routes/{id}";
const RADAR_TARGET_URI: &str = "/signalk/v2/api/vessels/self/radars/{radar_id}/targets/{target_id}";

/// How long a control PUT waits for the radar to object before it reports
/// success. Most controls only send a reply when they reject a value.
const CONTROL_REPLY_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(100);

#[derive(OpenApi)]
#[openapi(
    info(
        title = "Mayara Radar API",
        version = "REPLACED_WITH_SIGNALK_API_VERSION",
        description = "REST API for controlling marine radars. Supports Navico (Simrad, B&G, Lowrance), \
                       Furuno, and Raymarine radar systems. Provides endpoints for discovering radars, \
                       reading and setting control values, and accessing radar data via WebSocket streams."
    ),
    tags(
        (name = "Radars", description = "Radar discovery and capabilities"),
        (name = "Controls", description = "Read and modify radar control settings"),
        (name = "Targets", description = "ARPA target acquisition and tracking"),
        (name = "Configuration", description = "Server and network configuration"),
        (name = "Stream", description = "Real-time WebSocket stream for control updates")
    ),
    paths(
        get_radars,
        get_radar_info,
        get_interfaces,
        get_status,
        get_network_check,
        get_telemetry,
        set_telemetry,
        diagnostics::get_diagnostics,
        get_radar,
        get_control_values,
        set_control_values,
        get_control_value,
        set_control_value,
        get_targets,
        acquire_target,
        delete_target,
        control_stream_docs,
        get_route,
    ),
    components(schemas(
        RadarControlIdParam,
        RadarApiV3,
        RadarsResponse,
        ServerStatus,
        KnownRadarApi,
        NetworkCheck,
        TelemetryState,
        TelemetryConsentRequest,
        Capabilities,
        BareControlValue,
        // Target types
        ArpaTargetApi,
        AcquireTargetRequest,
        AcquireTargetResponse,
        // WebSocket message types
        SignalKDelta,
        Subscription,
        Desubscription,
        RadarControlValue,
    ))
)]
struct ApiDoc;

pub(crate) fn routes(axum: axum::Router<Web>) -> axum::Router<Web> {
    axum.route(BASE_URI, get(get_radars))
        .route(INTERFACES_URI, get(get_interfaces))
        .route(STATUS_URI, get(get_status))
        .route(NETWORK_CHECK_URI, get(get_network_check))
        .route(TELEMETRY_URI, get(get_telemetry).put(set_telemetry))
        .route(
            diagnostics::DIAGNOSTICS_URI,
            get(diagnostics::get_diagnostics),
        )
        .route(CONTROL_URI, get(control_stream_handler))
        .route(SPOKES_URI, get(spokes_handler))
        .route(RADAR_URI, get(get_radar_info))
        .route(RADAR_CAPABILITIES_URI, get(get_radar))
        .route(
            RADAR_CONTROLS_URI,
            get(get_control_values).put(set_control_values),
        )
        .route(
            RADAR_CONTROL_URI,
            get(get_control_value).put(set_control_value),
        )
        .route(RADAR_TARGETS_URI, get(get_targets).post(acquire_target))
        .route(RADAR_TARGET_URI, axum::routing::delete(delete_target))
        .route(ROUTE_URI, get(get_route))
        .route(OPENAPI_URI, get(openapi_json))
        .merge(SwaggerUi::new("/swagger-ui").config(SwaggerConfig::new([OPENAPI_URI])))
}

fn openapi_spec() -> utoipa::openapi::OpenApi {
    let mut spec = ApiDoc::openapi();
    spec.info.version = mayara::SIGNALK_RADAR_API_VERSION.to_string();
    spec
}

pub(crate) fn api_endpoint_list() -> Vec<String> {
    let spec = openapi_spec();
    let mut endpoints = vec!["GET  /signalk".to_string()];
    for (path, item) in &spec.paths.paths {
        let methods: &[(&str, &Option<_>)] = &[
            ("GET ", &item.get),
            ("PUT ", &item.put),
            ("POST", &item.post),
            ("DEL ", &item.delete),
        ];
        for (method, op) in methods {
            if op.is_some() && path.as_str() != CONTROL_URI && path.as_str() != SPOKES_URI {
                endpoints.push(format!("{} {}", method, path));
            }
        }
    }
    endpoints.push(format!("WS   {}", CONTROL_URI));
    endpoints.push(format!("WS   {}", SPOKES_URI));
    endpoints.sort_by(|a, b| a[5..].cmp(&b[5..]));
    endpoints
}

/// The answer Signal K servers give to a request that changes something.
///
/// Every server in the ecosystem replies in this shape, so a client can read
/// one thing whether it is talking to signalk-server or to mayara — including
/// when the request failed, which is when a plain-text body helps a client
/// least.
#[derive(Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SignalKResponse {
    /// `COMPLETED` when the request was carried out, `FAILED` otherwise.
    #[schema(example = "COMPLETED")]
    state: &'static str,
    /// Repeated from the HTTP status, as Signal K clients read it from here.
    #[schema(example = 200)]
    status_code: u16,
    #[schema(example = "OK")]
    message: String,
}

impl SignalKResponse {
    fn ok() -> Response {
        Self {
            state: "COMPLETED",
            status_code: StatusCode::OK.as_u16(),
            message: "OK".to_string(),
        }
        .into_response()
    }

    fn failed(status: StatusCode, message: impl Into<String>) -> Response {
        Self {
            state: "FAILED",
            status_code: status.as_u16(),
            message: message.into(),
        }
        .into_response()
    }
}

impl IntoResponse for SignalKResponse {
    fn into_response(self) -> Response {
        let status =
            StatusCode::from_u16(self.status_code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        (status, Json(self)).into_response()
    }
}

/// A JSON body that reports a malformed request the way the rest of the API
/// does. Axum's own rejection answers 422 in plain text, where Signal K
/// clients expect 400 and the response envelope.
pub(crate) struct SignalKJson<T>(pub(crate) T);

impl<T, S> extract::FromRequest<S> for SignalKJson<T>
where
    Json<T>: extract::FromRequest<S, Rejection = extract::rejection::JsonRejection>,
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request(
        req: extract::Request,
        state: &S,
    ) -> Result<Self, <Self as extract::FromRequest<S>>::Rejection> {
        match Json::<T>::from_request(req, state).await {
            Ok(Json(value)) => Ok(SignalKJson(value)),
            Err(rejection) => Err(SignalKResponse::failed(
                StatusCode::BAD_REQUEST,
                rejection.body_text(),
            )),
        }
    }
}

fn no_such_radar(radar_id: &str, radars: &SharedRadars) -> Response {
    let keys = radars.get_keys();
    SignalKResponse::failed(
        StatusCode::NOT_FOUND,
        format!("Unknown radar '{}' -- use {:?} instead", radar_id, keys),
    )
}

async fn openapi_json() -> impl IntoResponse {
    let json = serde_json::to_string_pretty(&openapi_spec()).unwrap();
    (
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        json,
    )
}

/// Generate the OpenAPI specification as a JSON string
pub fn generate_openapi_json() -> String {
    serde_json::to_string_pretty(&openapi_spec()).unwrap()
}

/// Information about a detected radar.
///
/// The spoke and control-stream WebSockets are not listed here: they are always
/// reached by convention from the host serving this response —
/// `…/radars/{id}/spokes` and `/signalk/v1/stream` — so a client uses the same
/// construction whether it talks to mayara directly or through a Signal K server.
#[derive(Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
#[schema(as = RadarInfo, example = json!({
    "name": "HALO 034A",
    "brand": "Navico",
    "model": "HALO",
    "radarIpAddress": "192.168.1.50",
    "replay": false
}))]
struct RadarApiV3 {
    /// User-defined name or auto-detected model name
    #[schema(example = "HALO 034A")]
    name: String,
    /// Radar manufacturer brand (Navico, Furuno, Raymarine, Garmin)
    #[schema(example = "Navico")]
    brand: String,
    /// Radar model name if detected
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(example = "HALO")]
    model: Option<String>,
    /// IP address of the radar unit on the network
    #[schema(value_type = String, example = "192.168.1.50")]
    radar_ip_address: Ipv4Addr,
    /// True if this radar is sourced from a recording playback rather than a
    /// live network connection. Clients should treat playback radars as
    /// read-only — the server still accepts control writes via the WebSocket
    /// path but they have no effect on the recorded data stream.
    #[schema(example = false)]
    replay: bool,
}

impl From<&RadarInfo> for RadarApiV3 {
    fn from(info: &RadarInfo) -> Self {
        RadarApiV3 {
            name: info.controls.user_name(),
            brand: info.brand.to_string(),
            model: info.controls.model_name(),
            radar_ip_address: *info.addr.ip(),
            replay: info.replay(),
        }
    }
}

/// The `GET /radars` response: the Radar API version plus the discovered radars
/// keyed by radar ID. This envelope matches the signalk-server Radar API, so a
/// client sees the same shape whether it talks to mayara directly or through a
/// Signal K server.
#[derive(Serialize, ToSchema)]
#[schema(as = RadarsResponse)]
struct RadarsResponse {
    /// Radar API version (semver) this response conforms to.
    #[schema(example = "3.4.0")]
    version: String,
    /// Discovered radars, keyed by radar ID.
    ///
    /// Ordered, not a hash map: JSON objects carry no order of their own,
    /// so clients that take "the first radar" would otherwise get a
    /// different one from request to request. On a dual-range radar that
    /// means range A or range B at random.
    radars: BTreeMap<String, RadarApiV3>,
}

#[utoipa::path(
    get,
    path = "/signalk/v2/api/vessels/self/radars",
    summary = "List all active radars",
    description = "Returns the Radar API version and all radars that have been detected on the network and \
                   are currently online, keyed by radar ID. Entries carry no WebSocket URLs: the spoke and \
                   control streams are reached by convention from this host.",
    responses(
        (status = 200, body = RadarsResponse, description = "API version and map of radar IDs to radar information")
    ),
    tag = "Radars"
)]
async fn get_radars(State(state): State<Web>) -> Response {
    log::debug!("Radar list request");
    let mut radars: BTreeMap<String, RadarApiV3> = BTreeMap::new();
    for info in state.radars.get_discovered() {
        radars.insert(info.key(), RadarApiV3::from(&info));
    }
    Json(RadarsResponse {
        version: mayara::SIGNALK_RADAR_API_VERSION.to_string(),
        radars,
    })
    .into_response()
}

/// Whether this run keeps what the user sets up.
///
/// mayara runs fine without a settings file -- an unwritable config directory
/// costs the user their radar names and zones, never their radar -- so the
/// GUI needs to be able to say so on a page that has no WebSocket open.
#[derive(Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
struct ServerStatus {
    /// False when radar names, guard zones and exclusion zones set now are
    /// gone after a restart.
    settings_stored: bool,
    /// The settings file in use, or the one that cannot be written. Absent
    /// on a replay run, which wants none.
    #[serde(skip_serializing_if = "Option::is_none")]
    settings_path: Option<String>,
    /// Radars this install has seen before. Empty on a first run, and on any
    /// run that cannot store settings.
    known_radars: Vec<KnownRadarApi>,
    /// Brands this build can look for. A client must not offer the user a
    /// radar this server could never find.
    #[schema(example = json!(["Navico", "Furuno"]))]
    brands: Vec<Brand>,
    /// This server's clock, in milliseconds since the UNIX epoch. Spokes are
    /// stamped with it, so a client can tell how late a spoke reaches it.
    #[schema(example = 1765939200123u64)]
    time: u64,
}

/// A radar the user has had working before.
#[derive(Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
struct KnownRadarApi {
    /// `Navico`, `Furuno`, … Absent for a key written by a version that used
    /// a prefix this one does not know.
    #[serde(skip_serializing_if = "Option::is_none")]
    brand: Option<Brand>,
    #[schema(example = "Halo A")]
    name: String,
    #[schema(example = "HALO24")]
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<String>,
}

impl From<KnownRadar> for KnownRadarApi {
    fn from(known: KnownRadar) -> Self {
        KnownRadarApi {
            brand: known.brand,
            name: known.name,
            model: known.model,
        }
    }
}

impl ServerStatus {
    fn new(storage: SettingsStorage, known_radars: Vec<KnownRadar>) -> Self {
        let (settings_stored, settings_path) = match storage {
            SettingsStorage::Stored(path) => (true, Some(path.display().to_string())),
            SettingsStorage::Unwritable(path) => (false, Some(path.display().to_string())),
            SettingsStorage::NotWanted => (false, None),
        };

        ServerStatus {
            settings_stored,
            settings_path,
            known_radars: known_radars.into_iter().map(KnownRadarApi::from).collect(),
            brands: Brand::compiled_in(),
            time: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as u64),
        }
    }
}

/// Whether the GUI should ask the user about reporting that this install
/// works, and what they answered.
#[derive(Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
struct TelemetryState {
    /// `unasked` -- put the question to the user, once. `granted` / `denied`
    /// -- they have answered, or a packager answered for them. `unavailable`
    /// -- this run may not report at all, so never ask.
    #[schema(example = "unasked")]
    consent: &'static str,
}

/// The user's answer.
#[derive(Deserialize, ToSchema)]
struct TelemetryConsentRequest {
    /// True to report that this install works, false to keep quiet.
    consent: bool,
}

fn consent_name(consent: Consent) -> &'static str {
    match consent {
        Consent::Unavailable => "unavailable",
        Consent::Unasked => "unasked",
        Consent::Granted => "granted",
        Consent::Denied => "denied",
    }
}

#[utoipa::path(
    get,
    path = "/signalk/v2/api/vessels/self/radars/status",
    summary = "Get server status",
    description = "Reports whether this mayara run can store radar settings. When it cannot, \
                   radar names, guard zones and exclusion zones are lost on restart, and the \
                   same condition is sent to connecting clients as a \
                   `notifications.mayara.settingsNotStored` Signal K notification.",
    responses((status = 200, body = ServerStatus, description = "Server status")),
    tag = "Radars"
)]
async fn get_status(State(state): State<Web>) -> Response {
    Json(ServerStatus::new(
        state.radars.settings_storage(),
        state.radars.known_radars(),
    ))
    .into_response()
}

#[utoipa::path(
    get,
    path = "/signalk/v2/api/resources/routes/{id}",
    summary = "Read a route from the upstream Signal K server",
    description = "Passes a Signal K Resources API route through from the Signal K server mayara \
                   takes its navigation from, so the GUI can draw the whole active route \
                   (`navigation.course.activeRoute.href` on the stream) on the PPI. Available \
                   only when that server was found through its discovery endpoint.",
    params(("id" = String, Path, description = "Route id, the last part of the route's href")),
    responses(
        (status = 200, description = "The route, as the Signal K server returned it"),
        (status = 400, description = "Not a route id"),
        (status = 502, description = "The Signal K server could not be reached"),
        (status = 503, description = "No Signal K server with a REST API is known, or mayara \
                                      followed another one while the route was read")
    ),
    tag = "Configuration"
)]
async fn get_route(Path(id): Path<String>, State(state): State<Web>) -> Response {
    route_response(
        &id,
        mayara::course::fetch_route(&id, state.args.accept_invalid_certs).await,
    )
}

fn route_response(id: &str, route: Result<serde_json::Value, RouteFetchError>) -> Response {
    let response = match route {
        Ok(route) => Json(route).into_response(),
        Err(RouteFetchError::BadId) => {
            SignalKResponse::failed(StatusCode::BAD_REQUEST, format!("'{id}' is not a route id"))
        }
        Err(RouteFetchError::NoUpstream) => SignalKResponse::failed(
            StatusCode::SERVICE_UNAVAILABLE,
            "No Signal K server with a REST API is known",
        ),
        Err(RouteFetchError::Upstream(status)) => SignalKResponse::failed(
            StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY),
            format!("The Signal K server answered {status}"),
        ),
        Err(RouteFetchError::Unreachable(e)) => SignalKResponse::failed(StatusCode::BAD_GATEWAY, e),
        // The GUI reads again, from the server now followed.
        Err(RouteFetchError::Switched) => SignalKResponse::failed(
            StatusCode::SERVICE_UNAVAILABLE,
            "mayara followed another Signal K server while the route was read",
        ),
    };
    // The GUI reads the route again to pick up edits, and a route missing now
    // may be created a moment later; a stored answer would hide either.
    ([(axum::http::header::CACHE_CONTROL, "no-store")], response).into_response()
}

#[derive(Deserialize, ToSchema)]
struct ExpectationParam {
    /// `navico`, `furuno`, `garmin`, `koden`, `onwa`, `raymarine-rd`,
    /// `raymarine-quantum-mfd` or `raymarine-quantum-standalone`.
    #[schema(example = "raymarine-rd")]
    expectation: String,
}

#[utoipa::path(
    get,
    path = "/signalk/v2/api/vessels/self/radars/network-check/{expectation}",
    summary = "Can this host reach the radar the user is waiting for?",
    description = "Answers whether this host's addresses can carry a given kind of radar, for \
                   a discovery page that has found nothing and has to say something more useful \
                   than 'still searching'. Raymarine is split into three: an RD self-assigns a \
                   10/8 address, a Quantum on an MFD network is a DHCP client on 198.18/21, and \
                   a standalone Quantum can be anywhere (and is not supported yet).",
    params(("expectation" = String, Path, description = "What the user expects", example = "raymarine-rd")),
    responses(
        (status = 200, body = NetworkCheck, description = "Whether the network can carry it"),
        (status = 404, description = "Unknown kind of radar")
    ),
    tag = "Radars"
)]
async fn get_network_check(
    Path(params): Path<ExpectationParam>,
    State(state): State<Web>,
) -> Response {
    let Ok(expectation) = Expectation::from_str(&params.expectation) else {
        return SignalKResponse::failed(
            StatusCode::NOT_FOUND,
            format!("Unknown radar kind '{}'", params.expectation),
        );
    };

    let interfaces = diagnostics::fetch_interface_api(&state).await;
    Json(expectation.check(&interfaces)).into_response()
}

#[utoipa::path(
    get,
    path = "/signalk/v2/api/vessels/self/radars/telemetry",
    summary = "Whether to ask about anonymous usage reports",
    description = "Mayara can report, twice per run at most, that a radar delivered data and \
                   accepted a control change -- version, OS, radar brand and model, and a \
                   random install id. It asks first. `unasked` means the GUI should put the \
                   question; `unavailable` means this run may not report and must not ask.",
    responses((status = 200, body = TelemetryState, description = "Consent state")),
    tag = "Radars"
)]
async fn get_telemetry() -> Response {
    Json(TelemetryState {
        consent: consent_name(telemetry::consent()),
    })
    .into_response()
}

#[utoipa::path(
    put,
    path = "/signalk/v2/api/vessels/self/radars/telemetry",
    summary = "Answer the usage-report question",
    description = "Stores the user's answer in the settings file, so they are asked once. \
                   Ignored when this run may not report, or when the operator already \
                   answered through the MAYARA_TELEMETRY environment variable.",
    request_body(content = TelemetryConsentRequest, example = json!({"consent": true})),
    responses((status = 200, body = TelemetryState, description = "Consent state after the answer")),
    tag = "Radars"
)]
async fn set_telemetry(SignalKJson(request): SignalKJson<TelemetryConsentRequest>) -> Response {
    let consent = telemetry::set_consent(request.consent);
    log::info!("Usage stats consent set to {}", consent_name(consent));

    Json(TelemetryState {
        consent: consent_name(consent),
    })
    .into_response()
}

#[utoipa::path(
    get,
    path = "/signalk/v2/api/vessels/self/radars/{radar_id}",
    summary = "Get a single radar",
    description = "Returns discovery information for one radar by ID (the same entry as in the list). \
                   Live state is under /controls; static parameters under /capabilities.",
    params(
        ("radar_id" = String, Path, description = "Radar identifier", example = "nav1034A")
    ),
    responses(
        (status = 200, body = RadarApiV3, description = "Radar discovery information"),
        (status = 404, description = "Radar not found")
    ),
    tag = "Radars"
)]
async fn get_radar_info(Path(radar_id): Path<String>, State(state): State<Web>) -> Response {
    if let Some(info) = state.radars.get_by_key(&radar_id) {
        Json(RadarApiV3::from(&info)).into_response()
    } else {
        no_such_radar(&radar_id, &state.radars)
    }
}

#[utoipa::path(
    get,
    path = "/signalk/v2/api/vessels/self/radars/interfaces",
    summary = "List network interfaces",
    description = "Returns information about which network interfaces are available and which radar brands \
                   are listening on each interface. Useful for diagnosing network configuration issues.",
    responses(
        (status = 200, body = InterfaceApi, description = "Network interface status for each radar brand")
    ),
    tag = "Configuration"
)]
async fn get_interfaces(State(state): State<Web>, headers: hyper::header::HeaderMap) -> Response {
    let host: String = match headers.get(axum::http::header::HOST) {
        Some(host) => host.to_str().unwrap_or("localhost").to_string(),
        None => "localhost".to_string(),
    };

    log::debug!("Interface state request for host '{}'", host);

    let (tx, mut rx) = mpsc::channel(1);
    if state.tx_interface_request.send(Some(tx)).is_err() {
        return Json(InterfaceApi::default()).into_response();
    }
    match rx.recv().await {
        Some(api) => Json(api).into_response(),
        _ => Json(InterfaceApi::default()).into_response(),
    }
}

/// Static capabilities and configuration of a radar unit
#[derive(Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
#[schema(example = json!({
    "maxRange": 74080,
    "minRange": 50,
    "supportedRanges": [50, 75, 100, 250, 500, 750, 1000, 1500, 2000, 3000, 4000, 6000, 8000, 12000, 16000, 24000, 36000, 48000, 64000, 74080],
    "spokesPerRevolution": 2048,
    "maxSpokeLength": 1024,
    "pixelValues": 16,
    "legend": {
        "dopplerApproaching": 5,
        "dopplerReceding": 6,
        "historyStart": 7,
        "lowReturn": 1,
        "mediumReturn": 2,
        "strongReturn": 3,
        "pixelColors": 4,
        "pixels": [
            { "color": "#00000000", "type": "normal"},
            { "color": "#0000ffff", "type": "normal"},
            { "color": "#00ff00ff", "type": "normal"},
            { "color": "#ff0000ff", "type": "normal"},
            { "color": "#ff00ffff", "type": "dopplerApproaching" },
            { "color": "#00ff00ff", "type": "dopplerReceding" },
            { "color": "#ffffffff", "type": "history" },
        ]
    },
    "hasDoppler": true,
    "hasDualRange": true,
    "hasDualRadar": false,
    "hasSparseSpokes": false,
    "noTransmitSectors": 2,
    "stationary": false,
    "controls": {}
}))]
struct Capabilities {
    /// Maximum supported range in meters
    #[schema(example = 74080)]
    max_range: u32,
    /// Minimum supported range in meters
    #[schema(example = 50)]
    min_range: u32,
    /// List of all supported range values in meters
    #[schema(example = json!([50, 75, 100, 250, 500, 750, 1000, 1500, 2000, 3000]))]
    supported_ranges: Vec<u32>,
    /// Number of spokes (radial lines) per full rotation
    #[schema(example = 2048)]
    spokes_per_revolution: u16,
    /// Maximum number of samples per spoke
    #[schema(example = 1024)]
    max_spoke_length: u16,
    /// Number of distinct pixel intensity values
    #[schema(example = 16)]
    pixel_values: u8,
    /// Color mapping legend for interpreting spoke data (pixel value to color/type mapping)
    legend: Legend,
    /// Whether this radar supports Doppler velocity detection
    #[schema(example = true)]
    has_doppler: bool,
    /// Whether this radar supports simultaneous dual-range operation
    #[schema(example = true)]
    has_dual_range: bool,
    /// Whether this is part of a dual-radar system
    #[schema(example = false)]
    has_dual_radar: bool,
    /// Whether this radar produces fewer spokes than spokes_per_revolution indicates
    #[schema(example = false)]
    has_sparse_spokes: bool,
    /// Number of configurable no-transmit sectors
    #[schema(example = 2)]
    no_transmit_sectors: u8,
    /// Whether this radar is configured as stationary (shore-based)
    #[schema(example = false)]
    stationary: bool,
    /// Map of control IDs to their definitions and current state
    controls: HashMap<ControlId, Control>,
}

impl Capabilities {
    fn new(info: RadarInfo, controls: HashMap<ControlId, Control>) -> Self {
        Capabilities {
            max_range: info.ranges.all.last().map_or(0, |r| r.distance() as u32),
            min_range: info.ranges.all.first().map_or(0, |r| r.distance() as u32),
            supported_ranges: info
                .ranges
                .all
                .iter()
                .map(|r| r.distance() as u32)
                .collect(),
            spokes_per_revolution: info.picture_spokes(),
            max_spoke_length: info.picture_spoke_len(),
            pixel_values: info.pixel_values,
            legend: info.get_legend(),
            has_doppler: info.doppler,
            has_dual_range: info.dual_range,
            has_dual_radar: info.dual.is_some(),
            has_sparse_spokes: info.sparse_spokes,
            no_transmit_sectors: controls
                .iter()
                .filter(|(ctype, _)| {
                    matches!(
                        ctype,
                        ControlId::NoTransmitSector1
                            | ControlId::NoTransmitSector2
                            | ControlId::NoTransmitSector3
                            | ControlId::NoTransmitSector4
                    )
                })
                .count() as u8,
            stationary: info.stationary,
            controls,
        }
    }
}

#[utoipa::path(
    get,
    path = "/signalk/v2/api/vessels/self/radars/{radar_id}/capabilities",
    summary = "Get radar capabilities",
    description = "Returns static information about a specific radar including supported ranges, \
                   spoke resolution, Doppler support, and available controls. This information \
                   does not change during radar operation.",
    params(
        ("radar_id" = String, Path, description = "Radar identifier (e.g., 'nav1034A')", example = "nav1034A")
    ),
    responses(
        (status = 200, body = Capabilities, description = "Radar capabilities and control definitions"),
        (status = 404, description = "Radar not found")
    ),
    tag = "Radars"
)]
async fn get_radar(
    Path(radar_id): Path<String>,
    State(state): State<Web>,
    headers: hyper::header::HeaderMap,
) -> Response {
    log::debug!(
        "Radar capabilities request for host '{}'",
        headers
            .get(axum::http::header::HOST)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("unknown")
    );

    if let Some(info) = state.radars.get_by_key(&radar_id) {
        let controls = info.controls.get_controls();
        let v = Capabilities::new(info, controls);

        Json(v).into_response()
    } else {
        no_such_radar(&radar_id, &state.radars)
    }
}

// =============================================================================
// Control Value REST API Handler
// =============================================================================

/// Parameters for control-specific endpoints
#[derive(Deserialize, ToSchema)]
#[allow(dead_code)] // Instantiation hidden in extractor
struct RadarControlIdParam {
    /// Radar identifier (e.g., 'nav1034A')
    #[schema(example = "nav1034A")]
    radar_id: String,
    /// Control identifier (e.g., 'gain', 'range', 'sea')
    #[schema(example = "gain")]
    control_id: String,
}

#[utoipa::path(
    put,
    path = "/signalk/v2/api/vessels/self/radars/{radar_id}/controls/{control_id}",
    summary = "Set a control value",
    description = "Sets the value of a specific radar control. The request body varies by control type: \
                   simple controls use 'value', controls with auto mode use 'value' and 'auto', \
                   guard zones use 'value', 'endValue', 'startDistance', 'endDistance', and 'enabled'. \
                   Enabling a guard zone or turning on 'dopplerAutoTrack' is refused while the \
                   read-only 'targetTracking' control is 2 or more.",
    params(
        ("radar_id" = String, Path, description = "Radar identifier", example = "nav1034A"),
        ("control_id" = String, Path, description = "Control identifier (e.g., gain, range, sea, guardZone1, ...)", example = "gain")
    ),
    request_body(
        content = BareControlValue,
        description = "Control value to set",
        example = json!({"value": 50, "auto": false})
    ),
    responses(
        (status = 200, description = "Control value set successfully"),
        (status = 400, description = "Value out of range or invalid, or target tracking unavailable"),
        (status = 404, description = "Radar or control not found")
    ),
    tag = "Controls"
)]
async fn set_control_value(
    Path(params): Path<RadarControlIdParam>,
    State(state): State<Web>,
    SignalKJson(request): SignalKJson<BareControlValue>,
) -> Response {
    let (radar_id, control_id) = (params.radar_id, params.control_id);
    log::info!(
        "PUT control {} = {:?} for radar {}",
        control_id,
        request,
        radar_id
    );

    // Get the radar info and control without holding the lock across await
    let (controls, control_value, radar_key, radar_identity) = {
        match state.radars.get_by_key(&radar_id) {
            Some(radar) => {
                // Any control PUT means someone is interacting with this
                // radar — exit idle synchronously so the response stream
                // and any subsequent spoke decode kicks in this tick, not
                // the next 5s recheck.
                radar.wake_up();
                // Look up the control by name
                let control = match radar.controls.get_by_id(&control_id) {
                    Some(c) => c,
                    None => {
                        let all = radar.controls.get_control_keys();
                        return SignalKResponse::failed(
                            StatusCode::NOT_FOUND,
                            format!("Unknown control '{}' -- use {:?} instead", control_id, all),
                        );
                    }
                };

                let control_value = ControlValue::from_request(control.item().control_id, request);
                log::debug!("Map request to controlValue {:?}", control_value);
                (
                    radar.controls.clone(),
                    control_value,
                    radar.key(),
                    RadarIdentity::from(&radar),
                )
            }
            None => {
                return no_such_radar(&radar_id, &state.radars);
            }
        }
    };
    // Lock is released here

    // Create a channel for the reply
    let (reply_tx, mut reply_rx) = tokio::sync::mpsc::channel(1);

    // Check if this control should trigger persistence save
    let needs_persistence = control_needs_persistence(control_value.id);
    let control_name = control_value.id.to_string();

    // Send the control request
    state.radars.note_client_request(&radar_key, &control_value);
    if let Err(e) = controls.process_client_request(control_value, reply_tx) {
        return SignalKResponse::failed(StatusCode::BAD_REQUEST, e.to_string());
    }

    // Save persistence for controls that need it
    if needs_persistence {
        state.radars.save_persistence(&radar_key);
    }

    // Wait briefly for a reply (error response)
    // Most controls don't reply on success, only on error
    tokio::select! {
        reply = reply_rx.recv() => {
            match reply {
                Some(cv) if cv.error.is_some() => {
                    return SignalKResponse::failed(StatusCode::BAD_REQUEST, cv.error.unwrap());
                }
                _ => {}
            }
        }
        _ = tokio::time::sleep(CONTROL_REPLY_TIMEOUT) => {
            // No error reply within timeout, assume success
        }
    }

    // The canonical control name, not the spelling the caller happened to
    // use: the path match is case-insensitive, and every control path has to
    // report the same name for the same control.
    telemetry::note_control_ok(&control_name, radar_identity);

    SignalKResponse::ok()
}

// =============================================================================
// Target Acquisition REST API Handler
// =============================================================================

/// Request body for manual target acquisition
/// Supports two modes: lat/lon or bearing/distance from radar
#[derive(Deserialize, Debug, ToSchema)]
#[serde(rename_all = "camelCase")]
#[schema(example = json!({
    "bearing": 1.0,
    "distance": 1852.0
}))]
struct AcquireTargetRequest {
    /// Target bearing in radians true [0, 2π).
    #[serde(
        default,
        deserialize_with = "mayara::util::deserialize_optional_number"
    )]
    #[schema(example = 1.0)]
    bearing: Option<f64>,
    /// Target distance in meters
    #[serde(
        default,
        deserialize_with = "mayara::util::deserialize_optional_number"
    )]
    #[schema(example = 1852.0)]
    distance: Option<f64>,
    /// Target latitude in decimal degrees (alternative to bearing/distance)
    #[serde(
        default,
        deserialize_with = "mayara::util::deserialize_optional_number"
    )]
    #[schema(example = 52.3702)]
    latitude: Option<f64>,
    /// Target longitude in decimal degrees (alternative to bearing/distance)
    #[serde(
        default,
        deserialize_with = "mayara::util::deserialize_optional_number"
    )]
    #[schema(example = 4.8952)]
    longitude: Option<f64>,
}

/// Response for successful target acquisition
#[derive(Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
#[schema(example = json!({
    "targetId": 1,
    "radarId": "nav1034A"
}))]
struct AcquireTargetResponse {
    /// Id of the acquired target, as it appears in the target list and in
    /// `radars.{id}.targets.{tid}` stream updates
    #[schema(example = 1)]
    target_id: u64,
    /// Radar that is tracking this target
    #[schema(example = "nav1034A")]
    radar_id: String,
}

#[utoipa::path(
    post,
    path = "/signalk/v2/api/vessels/self/radars/{radar_id}/targets",
    summary = "Acquire a target at position",
    description = "Manually acquire an ARPA target at the specified geographic position. \
                   The target will be tracked and reported via the delta stream. \
                   Use this for click-to-acquire functionality in the GUI. \
                   Refused while the radar's read-only `targetTracking` control is 2 or more, \
                   with an error such as \"Target tracking unavailable: no GPS position\".",
    params(
        ("radar_id" = String, Path, description = "Radar identifier", example = "nav1034A")
    ),
    request_body(
        content = AcquireTargetRequest,
        description = "Geographic position to acquire target at",
        example = json!({"latitude": 52.3702, "longitude": 4.8952})
    ),
    responses(
        (status = 200, body = AcquireTargetResponse, description = "Target acquired successfully"),
        (status = 400, description = "Target tracking not enabled or unavailable, or invalid position"),
        (status = 404, description = "Radar not found")
    ),
    tag = "Targets"
)]
async fn acquire_target(
    Path(radar_id): Path<String>,
    State(state): State<Web>,
    SignalKJson(request): SignalKJson<AcquireTargetRequest>,
) -> Response {
    log::info!(
        "MARPA acquire_target request for radar {}: {:?}",
        radar_id,
        request
    );

    // Verify radar exists
    let radar = match state.radars.get_by_key(&radar_id) {
        Some(r) => r,
        None => return no_such_radar(&radar_id, &state.radars),
    };

    // Get tracker command channel
    let command_tx = match state.radars.get_tracker_command_tx() {
        Some(tx) => tx,
        None => {
            return SignalKResponse::failed(
                StatusCode::BAD_REQUEST,
                "Target tracking not enabled (use --targets arpa)".to_string(),
            );
        }
    };

    if let Err(e) = radar.controls.require_tracking() {
        return SignalKResponse::failed(StatusCode::BAD_REQUEST, e.to_string());
    }

    // Compute target position from either lat/lon or bearing/distance
    let position = match (
        request.latitude,
        request.longitude,
        request.bearing,
        request.distance,
    ) {
        (Some(lat), Some(lon), _, _) => {
            // Direct lat/lon provided
            GeoPosition::new(lat, lon)
        }
        (_, _, Some(bearing), Some(distance)) => {
            // Bearing/distance from radar - need radar position
            let radar_pos = match radar.antenna_position() {
                Some(pos) => pos,
                None => {
                    return SignalKResponse::failed(
                        StatusCode::BAD_REQUEST,
                        "No radar position available for bearing/distance conversion".to_string(),
                    );
                }
            };
            radar_pos.position_from_bearing(bearing, distance)
        }
        _ => {
            return SignalKResponse::failed(
                StatusCode::BAD_REQUEST,
                "Must provide either latitude/longitude or bearing/distance".to_string(),
            );
        }
    };

    // Get radar position for API conversion (bearing/distance calculation)
    let radar_position = radar.antenna_position();

    // Create MARPA request
    let marpa_request = MarpaRequest {
        radar_key: radar.key(),
        position,
        radar_position,
        time: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0),
        size_meters: 30.0, // Default ship size estimate
    };

    let (response_tx, response_rx) = tokio::sync::oneshot::channel();
    if let Err(e) = command_tx
        .send(TrackerCommand::Marpa {
            request: marpa_request,
            response_tx,
        })
        .await
    {
        log::error!("Failed to send MARPA request: {}", e);
        return SignalKResponse::failed(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to send acquisition request".to_string(),
        );
    }
    let target_id = match response_rx.await {
        Ok(id) => id,
        Err(e) => {
            log::error!("Failed to receive MARPA response: {}", e);
            return SignalKResponse::failed(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to receive acquisition response".to_string(),
            );
        }
    };

    Json(AcquireTargetResponse {
        target_id,
        radar_id: radar.key(),
    })
    .into_response()
}

#[utoipa::path(
    get,
    path = "/signalk/v2/api/vessels/self/radars/{radar_id}/targets",
    summary = "Get tracked targets",
    description = "Returns all currently tracked ARPA/MARPA targets for this radar. \
                   With `--merge-targets` the radars share one target list, which every \
                   radar returns. Targets include position, motion, and danger assessment data.",
    params(
        ("radar_id" = String, Path, description = "Radar identifier", example = "nav1034A")
    ),
    responses(
        (status = 200, body = Vec<ArpaTargetApi>, description = "List of tracked targets"),
        (status = 400, description = "Target tracking not enabled"),
        (status = 404, description = "Radar not found")
    ),
    tag = "Targets"
)]
async fn get_targets(Path(radar_id): Path<String>, State(state): State<Web>) -> Response {
    log::debug!("Get targets for radar {}", radar_id);

    // Verify radar exists
    let Some(radar) = state.radars.get_by_key(&radar_id) else {
        return no_such_radar(&radar_id, &state.radars);
    };

    // Bearing and distance are told from this radar's antenna
    let radar_position = radar.antenna_position();

    // Get tracker command channel
    let command_tx = match state.radars.get_tracker_command_tx() {
        Some(tx) => tx,
        None => {
            return SignalKResponse::failed(
                StatusCode::BAD_REQUEST,
                "Target tracking not enabled (use --targets arpa)".to_string(),
            );
        }
    };

    // Create oneshot channel for response
    let (response_tx, response_rx) = tokio::sync::oneshot::channel();

    // Send get targets command
    if let Err(e) = command_tx
        .send(TrackerCommand::GetTargets {
            radar_key: Some(radar_id),
            radar_position,
            response_tx,
        })
        .await
    {
        log::error!("Failed to send get targets request: {}", e);
        return SignalKResponse::failed(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to send get targets request".to_string(),
        );
    }

    // Wait for response
    match response_rx.await {
        Ok(targets) => Json(targets).into_response(),
        Err(e) => {
            log::error!("Failed to receive targets response: {}", e);
            SignalKResponse::failed(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to receive targets response".to_string(),
            )
        }
    }
}

/// Parameters for target-specific endpoints
#[derive(Deserialize, ToSchema)]
#[allow(dead_code)] // Instantiation hidden in extractor
struct RadarTargetIdParam {
    /// Radar identifier (e.g., 'nav1034A')
    #[schema(example = "nav1034A")]
    radar_id: String,
    /// Target identifier
    #[schema(example = 1)]
    target_id: u64,
}

#[utoipa::path(
    delete,
    path = "/signalk/v2/api/vessels/self/radars/{radar_id}/targets/{target_id}",
    summary = "Cancel target tracking",
    description = "Stops tracking a specific target. The target will be removed and \
                   a null update broadcast via the delta stream.",
    params(
        ("radar_id" = String, Path, description = "Radar identifier", example = "nav1034A"),
        ("target_id" = u64, Path, description = "Target identifier", example = 1)
    ),
    responses(
        (status = 200, description = "Target tracking cancelled"),
        (status = 400, description = "Target tracking not enabled"),
        (status = 404, description = "Radar or target not found")
    ),
    tag = "Targets"
)]
async fn delete_target(
    Path(params): Path<RadarTargetIdParam>,
    State(state): State<Web>,
) -> Response {
    let (radar_id, target_id) = (params.radar_id, params.target_id);
    log::info!("Delete target {} for radar {}", target_id, radar_id);

    // Verify radar exists
    if state.radars.get_by_key(&radar_id).is_none() {
        return no_such_radar(&radar_id, &state.radars);
    }

    // Get tracker command channel
    let command_tx = match state.radars.get_tracker_command_tx() {
        Some(tx) => tx,
        None => {
            return SignalKResponse::failed(
                StatusCode::BAD_REQUEST,
                "Target tracking not enabled (use --targets arpa)".to_string(),
            );
        }
    };

    // Send delete command
    if let Err(e) = command_tx.try_send(TrackerCommand::DeleteTarget {
        radar_key: radar_id,
        target_id,
    }) {
        log::error!("Failed to send delete target request: {}", e);
        return SignalKResponse::failed(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to send delete request".to_string(),
        );
    }

    SignalKResponse::ok()
}

#[utoipa::path(
    get,
    path = "/signalk/v2/api/vessels/self/radars/{radar_id}/controls/{control_id}",
    summary = "Get a control value",
    description = "Returns the current value and state of a specific radar control.",
    params(
        ("radar_id" = String, Path, description = "Radar identifier", example = "nav1034A"),
        ("control_id" = String, Path, description = "Control identifier", example = "Gain")
    ),
    responses(
        (status = 200, body = BareControlValue, description = "Current control value and state"),
        (status = 404, description = "Control not found"),
        (status = 404, description = "Radar not found")
    ),
    tag = "Controls"
)]
async fn get_control_value(
    Path(params): Path<RadarControlIdParam>,
    State(state): State<Web>,
) -> Response {
    let (radar_id, control_id) = (params.radar_id, params.control_id);
    log::debug!("GET radar {} control {}", radar_id, control_id,);

    // Get the radar info and control  without holding the lock across await
    let radars = state.radars;

    match radars.get_by_key(&radar_id) {
        Some(radar) => {
            // Look up the control by name
            match radar.controls.get_by_id(&control_id) {
                Some(c) => {
                    let control_value = ControlValue::from(&c, None);
                    Json(BareControlValue::from(control_value)).into_response()
                }
                None => {
                    // Debug: list all available controls
                    let available = radar.controls.get_control_keys();
                    log::warn!(
                        "Control '{}' not found. Available controls: {:?}",
                        control_id,
                        available
                    );
                    SignalKResponse::failed(
                        StatusCode::NOT_FOUND,
                        format!(
                            "Unknown control '{}' -- use {:?} instead",
                            control_id, available
                        ),
                    )
                }
            }
        }
        None => no_such_radar(&radar_id, &radars),
    }
}

//
// "version": "1.0.0",
//   "self": "urn:mrn:signalk:uuid:705f5f1a-efaf-44aa-9cb8-a0fd6305567c",
//   "vessels": {
//     "urn:mrn:signalk:uuid:705f5f1a-efaf-44aa-9cb8-a0fd6305567c": {
//       "navigation": {
//         "speedOverGround": {
//           "value": 4.32693662,
//

#[utoipa::path(
    get,
    path = "/signalk/v2/api/vessels/self/radars/{radar_id}/controls",
    summary = "Get all control values",
    description = "Returns the current values of all radar controls for a specific radar. \
                   Controls include settings like Gain, Sea, Rain, Range, and operational modes.",
    params(
        ("radar_id" = String, Path, description = "Radar identifier", example = "nav1034A")
    ),
    responses(
        (status = 200, body = HashMap<String, BareControlValue>, description = "All control values keyed by control name"),
        (status = 404, description = "Radar not found")
    ),
    tag = "Controls"
)]
#[axum::debug_handler]
async fn get_control_values(Path(radar_id): Path<String>, State(state): State<Web>) -> Response {
    log::debug!("GET radar {} controls", radar_id);

    match state.radars.get_by_key(&radar_id) {
        Some(radar) => Json(get_controls(&radar)).into_response(),
        None => no_such_radar(&radar_id, &state.radars),
    }
}

#[utoipa::path(
    put,
    path = "/signalk/v2/api/vessels/self/radars/{radar_id}/controls",
    summary = "Set several control values",
    description = "Sets several radar controls in one request. The body is a map of control id \
                   to the same value object `PUT /controls/{control_id}` accepts, mirroring the \
                   shape returned by `GET /controls`. A JSON object has no inherent order, so \
                   controls are applied in a deterministic order by control id rather than the \
                   order they appear in the body; if any fail the response is 400 and names \
                   them, while the others still apply.",
    params(
        ("radar_id" = String, Path, description = "Radar identifier", example = "nav1034A")
    ),
    request_body(
        content = Object,
        description = "Map of control id to control value",
        example = json!({"gain": {"value": 50, "auto": false}, "range": {"value": 1852}})
    ),
    responses(
        (status = 200, description = "All control values set successfully"),
        (status = 400, description = "A control was named twice, or one or more values were \
                                      out of range or refused by the radar"),
        (status = 404, description = "Radar not found, or a control id is not known to it")
    ),
    tag = "Controls"
)]
async fn set_control_values(
    Path(radar_id): Path<String>,
    State(state): State<Web>,
    SignalKJson(request): SignalKJson<BTreeMap<String, BareControlValue>>,
) -> Response {
    log::info!("PUT {} controls for radar {}", request.len(), radar_id);

    // Resolve everything up front so the radar lock is not held across an await.
    let (controls, resolved, radar_key, radar_identity) = {
        match state.radars.get_by_key(&radar_id) {
            Some(radar) => {
                // Any control PUT means someone is interacting with this radar
                // — exit idle synchronously, as the single-control PUT does.
                radar.wake_up();
                let mut resolved = Vec::with_capacity(request.len());
                let mut unknown = Vec::new();
                for (control_id, value) in request {
                    match radar.controls.get_by_id(&control_id) {
                        Some(c) => {
                            resolved.push(ControlValue::from_request(c.item().control_id, value))
                        }
                        None => unknown.push(control_id),
                    }
                }
                if !unknown.is_empty() {
                    // Nothing has been applied yet, so reject the whole request
                    // rather than leave the radar half-updated.
                    unknown.sort();
                    let all = radar.controls.get_control_keys();
                    return SignalKResponse::failed(
                        StatusCode::NOT_FOUND,
                        format!("Unknown control(s) {:?} -- use {:?} instead", unknown, all),
                    );
                }
                // Distinct keys can name the same control, because control ids
                // are parsed rather than matched literally. Applying both would
                // make the result depend on which the map yielded last, so say
                // so instead of silently picking one.
                let mut seen = HashSet::new();
                let duplicates: Vec<String> = resolved
                    .iter()
                    .filter(|cv| !seen.insert(cv.id))
                    .map(|cv| format!("{:?}", cv.id))
                    .collect();
                if !duplicates.is_empty() {
                    return SignalKResponse::failed(
                        StatusCode::BAD_REQUEST,
                        format!("Control(s) {:?} named more than once", duplicates),
                    );
                }
                (
                    radar.controls.clone(),
                    resolved,
                    radar.key(),
                    RadarIdentity::from(&radar),
                )
            }
            None => {
                return no_such_radar(&radar_id, &state.radars);
            }
        }
    };

    let needs_persistence = resolved.iter().any(|cv| control_needs_persistence(cv.id));
    // One name stands for the batch; the first is the one the caller led with.
    let accepted = resolved
        .first()
        .map(|cv| cv.id.to_string())
        .unwrap_or_default();

    let mut failures: Vec<String> = Vec::new();
    for control_value in resolved {
        let id = control_value.id;
        let (reply_tx, mut reply_rx) = tokio::sync::mpsc::channel(1);

        state.radars.note_client_request(&radar_key, &control_value);
        if let Err(e) = controls.process_client_request(control_value, reply_tx) {
            failures.push(format!("{:?}: {}", id, e));
            continue;
        }

        // Same brief wait as the single-control PUT: most controls only reply
        // on error.
        tokio::select! {
            reply = reply_rx.recv() => {
                if let Some(cv) = reply
                    && let Some(err) = cv.error
                {
                    failures.push(format!("{:?}: {}", id, err));
                }
            }
            _ = tokio::time::sleep(CONTROL_REPLY_TIMEOUT) => {}
        }
    }

    if needs_persistence {
        state.radars.save_persistence(&radar_key);
    }

    if failures.is_empty() {
        telemetry::note_control_ok(&accepted, radar_identity);
        SignalKResponse::ok()
    } else {
        failures.sort();
        SignalKResponse::failed(StatusCode::BAD_REQUEST, failures.join("; "))
    }
}

/// Controls whose value survives a restart and so must be written to disk.
fn control_needs_persistence(id: ControlId) -> bool {
    matches!(
        id,
        ControlId::GuardZone1
            | ControlId::GuardZone2
            | ControlId::ExclusionZone1
            | ControlId::ExclusionZone2
            | ControlId::ExclusionZone3
            | ControlId::ExclusionZone4
            | ControlId::ExclusionRect1
            | ControlId::ExclusionRect2
            | ControlId::ExclusionRect3
            | ControlId::ExclusionRect4
            | ControlId::UserName
            | ControlId::AutoStandby
            // Kept by mayara for a radar that it aligns itself
            | ControlId::BearingAlignment
    )
}

fn get_controls(info: &RadarInfo) -> Value {
    let rcvs = info.controls.get_radar_control_values();
    let full: serde_json::Map<String, Value> = rcvs
        .iter()
        .map(|rcv| {
            (
                rcv.control_id.unwrap().to_string(),
                serde_json::to_value(BareControlValue::from(rcv.clone())).unwrap(),
            )
        })
        .collect();

    Value::Object(full)
}

// =============================================================================
// WebSocket Stream Handler
// =============================================================================

/// Query parameters for WebSocket stream connection
#[derive(Deserialize, Debug, ToSchema)]
#[serde(rename_all = "camelCase")]
struct SignalKWebSocket {
    /// Initial subscription mode: 'all' (default), 'self', or 'none'
    #[schema(example = "all")]
    subscribe: Option<String>,
    /// Send cached control values on connect: 'true' (default) or 'false'
    #[schema(example = "true")]
    send_cached_values: Option<String>,
}

/// Documentation endpoint for the WebSocket stream (not actually called)
#[utoipa::path(
    get,
    path = "/signalk/v1/stream",
    summary = "Real-time control stream (WebSocket)",
    description = "WebSocket endpoint for real-time bidirectional radar control communication.\n\n\
## Connection\n\
Connect via WebSocket to receive real-time control value updates.\n\n\
## Query Parameters\n\
- `subscribe`: Initial subscription mode\n\
  - `self` (default): Subscribe to updates for the current vessel\n\
  - `all`: Also subscribe to other vessels, such as AIS targets\n\
  - `none`: No initial subscriptions\n\
- `sendCachedValues`: Send current values on connect\n\
  - `true` (default): Send all current control values immediately\n\
  - `false`: Only send future updates\n\n\
## Client → Server Messages\n\n\
### Set Control Value\n\
Send a control command to change a radar setting:\n\
```json\n\
{\n\
  \"path\": \"radars.nav1034A.controls.gain\",\n\
  \"value\": 50\n\
}\n\
```\n\n\
For guard zones, include additional fields:\n\
```json\n\
{\n\
  \"path\": \"radars.nav1034A.controls.guardZone1\",\n\
  \"value\": 0,\n\
  \"endValue\": 90,\n\
  \"startDistance\": 100,\n\
  \"endDistance\": 500,\n\
  \"enabled\": true\n\
}\n\
```\n\n\
### Subscribe to Updates\n\
Subscribe to specific control paths with optional rate limiting:\n\
```json\n\
{\n\
  \"subscribe\": [\n\
    {\"path\": \"radars.*.controls.*\", \"period\": 1000},\n\
    {\"path\": \"radars.nav1034A.controls.gain\", \"policy\": \"instant\"}\n\
  ]\n\
}\n\
```\n\n\
Path patterns support wildcards:\n\
- `radars.*.controls.*` - all controls on all radars\n\
- `radars.nav1034A.controls.*` - all controls on specific radar\n\
- `*.gain` - gain control on all radars\n\n\
Subscription options:\n\
- `period`: Update interval in milliseconds (for fixed policy)\n\
- `minPeriod`: Minimum interval between updates\n\
- `policy`: Delivery policy\n\
  - `instant`: Send immediately when value changes\n\
  - `ideal`: Rate-limit to minPeriod\n\
  - `fixed`: Send at fixed intervals\n\n\
### Unsubscribe\n\
```json\n\
{\n\
  \"desubscribe\": [{\"path\": \"radars.*.controls.gain\"}]\n\
}\n\
```\n\n\
## Server → Client Messages\n\n\
### Delta Updates\n\
Control value changes are sent as delta messages:\n\
```json\n\
{\n\
  \"updates\": [{\n\
    \"$source\": \"mayara\",\n\
    \"timestamp\": \"2024-01-15T10:30:00Z\",\n\
    \"values\": [\n\
      {\"path\": \"radars.nav1034A.controls.gain\", \"value\": 50},\n\
      {\"path\": \"radars.nav1034A.controls.sea\", \"value\": 30, \"auto\": true}\n\
    ]\n\
  }]\n\
}\n\
```\n\n\
### Metadata\n\
On first connection, metadata describing each control is sent:\n\
```json\n\
{\n\
  \"updates\": [{\n\
    \"$source\": \"mayara\",\n\
    \"meta\": [\n\
      {\"path\": \"radars.nav1034A.controls.gain\", \"value\": {\"controlId\": \"gain\", \"type\": \"numeric\", ...}}\n\
    ]\n\
  }]\n\
}\n\
```",
    params(
        ("subscribe" = Option<String>, Query, description = "Initial subscription mode: 'all', 'self', or 'none'"),
        ("sendCachedValues" = Option<String>, Query, description = "Send cached values on connect: 'true' or 'false'")
    ),
    responses(
        (status = 101, description = "Switching Protocols - WebSocket connection established")
    ),
    tag = "Stream"
)]
#[allow(dead_code)]
async fn control_stream_docs() {}

async fn control_stream_handler(
    State(state): State<Web>,
    ConnectInfo(client): ConnectInfo<Client>,
    Query(params): Query<SignalKWebSocket>,
    ws: WebSocketUpgrade,
) -> Response {
    log::debug!(
        "stream request for \"/signalk/v1/stream\" params={:?}",
        params
    );

    let subscribe = match params.subscribe.as_deref() {
        None | Some("self") => Subscribe::SelfOnly,
        Some("all") => Subscribe::All,
        Some("none") => Subscribe::None,
        _ => {
            return SignalKResponse::failed(
                StatusCode::BAD_REQUEST,
                format!(
                    "Unknown subscribe value '{}' -- use 'none', 'self' or 'all' instead",
                    params.subscribe.unwrap()
                ),
            );
        }
    };
    let send_cached_values = match params.send_cached_values.as_deref() {
        None | Some("true") => true,
        Some("false") => false,
        _ => {
            return SignalKResponse::failed(
                StatusCode::BAD_REQUEST,
                format!(
                    "Unknown sendCachedValues value '{}' -- use 'false' or 'true' instead",
                    params.send_cached_values.unwrap()
                ),
            );
        }
    };

    let radars = state.radars.clone();
    let shutdown_tx = state.shutdown_tx;

    // finalize the upgrade process by returning upgrade callback.
    // we can customize the callback by sending additional info such as address.
    let ws = if state.args.no_websocket_compression {
        ws
    } else {
        ws.permessage_deflate()
    };
    ws.on_upgrade(move |socket| {
        ws_signalk_delta_shim(
            socket,
            client,
            subscribe,
            send_cached_values,
            radars,
            shutdown_tx,
        )
    })
}

async fn ws_signalk_delta_shim(
    mut socket: WebSocket,
    client: Client,
    subscribe: Subscribe,
    send_cached_values: bool,
    radars: SharedRadars,
    shutdown_tx: broadcast::Sender<()>,
) {
    if let Err(e) = ws_signalk_delta(
        &mut socket,
        client,
        subscribe,
        send_cached_values,
        radars,
        shutdown_tx,
    )
    .await
    {
        log::error!("SignalK stream error: {e}");
    }
    let _ = socket.close().await;
}

/// Actual websocket statemachine (one will be spawned per connection)
/// This needs to handle the (complex) Signal K state, which can request data from multiple
/// radars using a single websocket
///
async fn ws_signalk_delta(
    socket: &mut WebSocket,
    client: Client,
    subscribe: Subscribe,
    send_cached_values: bool,
    radars: SharedRadars,
    shutdown_tx: broadcast::Sender<()>,
) -> Result<(), RadarError> {
    let mut broadcast_control_rx = radars.new_sk_client_subscription();
    let (reply_tx, mut reply_rx) = tokio::sync::mpsc::channel::<ControlValue>(ControlId::COUNT);
    let mut meta_radar_data_sent: HashSet<String> = HashSet::new();
    let mut raised_error_alarms: HashSet<String> = HashSet::new();

    log::debug!(
        "Starting /signalk/v1/stream websocket subscribe={:?} send_cached_values={:?}",
        subscribe,
        send_cached_values
    );

    send_hello(socket).await?;

    let mut subscriptions = ActiveSubscriptions::new(subscribe);

    let mut sk_delta = SignalKDelta::new();

    // A client that asked for nothing gets nothing, control definitions
    // included — they describe data it has not subscribed to. Once it does
    // subscribe, the definitions travel with the first values it receives.
    if subscribe != Subscribe::None {
        sk_delta.add_meta_updates(&radars, &mut meta_radar_data_sent);
    }

    // Radar controls are own-ship data, so send the cached values on connect for
    // both `self` and `all` — only `none` waits for an explicit subscription.
    if send_cached_values && subscribe != Subscribe::None {
        for radar in radars.get_active() {
            let rcvs: Vec<RadarControlValue> = radar.controls.get_radar_control_values();
            log::info!(
                "Sending {} controls for radar '{}'",
                rcvs.len(),
                radar.key()
            );

            sk_delta.add_updates(rcvs);
        }

        // Note: ARPA target tracking not currently implemented

        // AIS vessels are NOT sent on initial connection.
        // They are sent when the client subscribes to "vessels.*"
    }

    sk_delta.add_settings_warning(&radars.settings_storage());

    if let Some(sk_delta) = sk_delta.build() {
        send_message(socket, sk_delta).await?;
    }
    send_standing_error_alarms(
        socket,
        &radars,
        &mut subscriptions,
        &mut raised_error_alarms,
    )
    .await?;

    // A fresh `sleep` per iteration would be cancelled and restarted by every
    // other branch, so on a busy radar the periodic delivery would starve and
    // a `fixed` subscription would answer once. An interval keeps its own
    // schedule across iterations; it is rebuilt only when a subscription
    // changes how often we have to wake.
    let mut period = subscriptions.get_timeout();
    let mut ticker = periodic_ticker(period);

    loop {
        let mut shutdown_rx = shutdown_tx.subscribe();

        if subscriptions.get_timeout() != period {
            period = subscriptions.get_timeout();
            ticker = periodic_ticker(period);
        }

        tokio::select! {
            _ = shutdown_rx.recv() => {
                log::debug!("Shutdown of /stream websocket");
                break Ok(());
            },

            // this is where we receive directed control messages meant just for us, they
            // are either error replies for an invalid control value or the full list of
            // controls.
            r = reply_rx.recv() => {
                match r {
                    Some(message) => {
                        if let Err(e) = send_message(socket, &message).await {
                            log::error!("send to websocket client: {e}");
                            break Err(e);
                        }

                    },
                    None => {
                        log::error!("Error on Control channel");
                        break Err(RadarError::NotConnected);
                    }
                }
            },
            r = broadcast_control_rx.recv() => {
                match r {
                    Ok(mut delta) => {
                        delta.apply_subscriptions(&mut subscriptions);
                        delta.add_meta_from_updates(&radars, &mut meta_radar_data_sent);

                        if let Some(sk_delta) = delta.build() {
                            sk_delta.note_radar_error_alarms(&mut raised_error_alarms);
                            send_message(socket, sk_delta).await?;
                        }
                    },
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        log::warn!("Control channel lagged by {n} messages, resuming");
                        // An alarm that ended among the missed messages would
                        // otherwise stay raised at this client for good.
                        if let Some(delta) = radars
                            .error_alarms_after_a_gap(&mut subscriptions, &raised_error_alarms)
                        {
                            delta.note_radar_error_alarms(&mut raised_error_alarms);
                            send_message(socket, delta).await?;
                        }
                    }
                    Err(e) => {
                        log::error!("Error on Control channel: {e}");
                        break Ok(());
                    }
                }
            },

            // receive control values from the client
            r = socket.recv() => {
                match r {
                    Some(Ok(message)) => {
                        match message {
                            Message::Text(message) => {
                                if !take_delta(message.as_str(), client) {
                                    handle_client_request(socket, message.as_str(), &mut subscriptions, &radars, reply_tx.clone(), &mut meta_radar_data_sent, &mut raised_error_alarms).await;
                                }
                            },
                            _ => {
                                log::debug!("Dropping unexpected message {:?}", message);
                            }
                        }

                    },
                    Some(Err(e)) => {
                        break map_axum_error(e);
                    },
                    None => {
                        // Stream has closed
                        log::debug!("Control websocket closed");
                        break Ok(());
                    }
                }
            }

            _ = ticker.tick() => {
                if let Err(e) = send_periodic(socket, &radars, &mut subscriptions, &mut meta_radar_data_sent).await
                {
                    log::warn!("Cannot send subscribed data to websocket");
                    break Err(e);
                }
            }
        }
    }
}

/// A ticker whose first tick is a full period away: the values as they stand
/// have just been sent, so the client is owed the next one, not another copy.
fn periodic_ticker(period: std::time::Duration) -> tokio::time::Interval {
    let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ticker
}

fn map_axum_error(e: axum::Error) -> Result<(), RadarError> {
    let msg = &format!("{:?}", e);
    log::debug!("Error reading websocket: {}", msg);
    if msg == "Protocol(ResetWithoutClosingHandshake)" {
        // Somebody pressed Ctrl-C in websocat, or client is likewise
        // careless in closing websocket
        return Ok(());
    }
    Err(e.into())
}

async fn send_message<T>(socket: &mut WebSocket, message: T) -> Result<(), RadarError>
where
    T: Serialize,
{
    let message: String = serde_json::to_string(&message).unwrap();
    socket
        .send(Message::Text(message.into()))
        .await
        .map_err(RadarError::Axum)?;
    Ok(())
}

#[derive(Deserialize, Debug)]
#[serde(untagged)]
#[allow(clippy::large_enum_variant)] // one-shot deserialization sink; `RadarControlValue` carries the full control payload, but this enum value never lives past the match in handle_client_request
enum StreamRequest {
    RadarControlValue(RadarControlValue),
    Subscription(Subscription),
    Desubscription(Desubscription),
    Put(StreamPut),
}

/// A Signal K PUT over the stream, which is how a client that talks to any
/// Signal K server writes a value:
///
/// ```json
/// {
///   "context": "vessels.self",
///   "requestId": "6b0e7f5a-...",
///   "put": { "path": "radars.nav1034A.controls.sea", "value": { "auto": true, "autoValue": -20 } }
/// }
/// ```
#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct StreamPut {
    /// Echoed back so a client can match the answer to what it asked.
    request_id: Option<String>,
    put: PutBody,
}

#[derive(Deserialize, Debug)]
struct PutBody {
    path: String,
    /// The control as a whole (`{"auto": true, "autoValue": -20}`) or, for a
    /// control that is only a number, that number.
    value: serde_json::Value,
}

/// The answer to a Signal K PUT, carrying the id of the request it belongs
/// to — a client may have several outstanding on one socket.
#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
struct StreamPutResponse {
    #[serde(skip_serializing_if = "Option::is_none")]
    request_id: Option<String>,
    state: &'static str,
    status_code: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
}

impl StreamPutResponse {
    fn completed(request_id: Option<String>) -> Self {
        Self {
            request_id,
            state: "COMPLETED",
            status_code: StatusCode::OK.as_u16(),
            message: None,
        }
    }

    fn failed(request_id: Option<String>, status: StatusCode, message: String) -> Self {
        Self {
            request_id,
            state: "FAILED",
            status_code: status.as_u16(),
            message: Some(message),
        }
    }
}

/// Turn a Signal K PUT into the control write mayara already knows how to do.
///
/// The path names the control and the value carries its fields, so the two
/// combine into the same request a client writing to this stream directly
/// would have sent.
fn control_value_from_put(put: PutBody) -> Result<RadarControlValue, serde_json::Error> {
    let mut body = match put.value {
        Value::Object(fields) => Value::Object(fields),
        // A control that is only a number is written as one.
        scalar => serde_json::json!({ "value": scalar }),
    };
    body["path"] = Value::String(put.path);

    serde_json::from_value(body)
}

//
// {
//   "context": "vessels.self",
//   "subscribe": [
//     {
//       "path": "radars.<id>.gain",
//       "period": 1000,
//       "format": "delta",
//       "policy": "ideal",
//       "minPeriod": 200
//     },
//     {
//       "path": "*.sea",
//       "period": 2000
//     },
//     {
//       "path": "radars.<id>.*",
//       "period": 2000
//     },
//     {
//       "path": "*",
//       "period": 10000
//     }
//   ]
// }
//

/// Takes a Signal K delta rather than a request: navigation from the chart
/// plotter that started us. Sent every second or so, so it is neither logged
/// at info nor answered, as Signal K servers do not answer deltas.
fn take_delta(message: &str, client: Client) -> bool {
    let Ok(delta) = serde_json::from_str::<Value>(message) else {
        return false;
    };
    if delta.get("updates").is_none() {
        return false;
    }
    // The plotter runs on this computer; another that uses a shared mayara may
    // not tell it where the boat is.
    if client.is_local() {
        let outcome = mayara::navdata::apply_parent_delta(&delta);
        log::trace!("Delta from client: {outcome:?}");
    }
    true
}

async fn handle_client_request(
    socket: &mut WebSocket,
    message: &str,
    subscriptions: &mut ActiveSubscriptions,
    radars: &SharedRadars,
    reply_tx: mpsc::Sender<ControlValue>,
    meta_sent: &mut HashSet<String>,
    raised_error_alarms: &mut HashSet<String>,
) {
    log::info!("Stream request: {}", message);

    let stream_request = serde_json::from_str::<StreamRequest>(message);

    log::info!("Decoded Stream request: {:?}", stream_request);

    let stream_request = match stream_request {
        Ok(stream_request) => stream_request,
        Err(e) => {
            // Saying nothing leaves a client waiting for an answer that is
            // never coming, with no way to tell a rejected request from one
            // still in flight.
            let response = StreamPutResponse::failed(
                None,
                StatusCode::BAD_REQUEST,
                format!("Cannot read this request: {e}"),
            );
            if let Err(e) = send_message(socket, response).await {
                log::warn!("Cannot tell the client its request was unreadable: {e}");
            }
            return;
        }
    };

    {
        let r = match stream_request {
            StreamRequest::Subscription(subscription) => {
                handle_subscription(
                    socket,
                    radars,
                    subscriptions,
                    subscription,
                    meta_sent,
                    raised_error_alarms,
                )
                .await
            }
            StreamRequest::Desubscription(desubscription) => {
                subscriptions.desubscribe(desubscription)
            }
            StreamRequest::RadarControlValue(rcv) => {
                handle_control_request(message, radars, reply_tx, rcv).await
            }
            StreamRequest::Put(put) => {
                handle_put_request(socket, message, radars, reply_tx, put).await;
                return;
            }
        };
        match r {
            Ok(()) => {}
            Err(e) => {
                let cv = BareControlValue::new_error(e.to_string());
                let str_message: String = serde_json::to_string(&cv).unwrap();
                log::debug!("stream error {}", str_message);
                let ws_message = Message::Text(str_message.into());

                let _ = socket.send(ws_message).await;
            }
        }
    }
}

/// Carry out a Signal K PUT and answer it, whichever way it went. A client
/// waits on the answer to know its request was seen at all, so every path
/// through here sends one.
async fn handle_put_request(
    socket: &mut WebSocket,
    message: &str,
    radars: &SharedRadars,
    reply_tx: mpsc::Sender<ControlValue>,
    put: StreamPut,
) {
    let request_id = put.request_id;

    let response = match control_value_from_put(put.put) {
        Err(e) => StreamPutResponse::failed(
            request_id,
            StatusCode::BAD_REQUEST,
            format!("Cannot read the value to put: {e}"),
        ),
        Ok(rcv) => match handle_control_request(message, radars, reply_tx, rcv).await {
            Ok(()) => StreamPutResponse::completed(request_id),
            Err(e) => StreamPutResponse::failed(
                request_id,
                match e {
                    RadarError::NoSuchRadar(_) | RadarError::CannotParseControlId(_) => {
                        StatusCode::NOT_FOUND
                    }
                    _ => StatusCode::BAD_REQUEST,
                },
                e.to_string(),
            ),
        },
    };

    if let Err(e) = send_message(socket, response).await {
        log::warn!("Cannot answer a put over the stream: {e}");
    }
}

async fn handle_control_request(
    message: &str,
    radars: &SharedRadars,
    reply_tx: mpsc::Sender<ControlValue>,
    mut rcv: RadarControlValue,
) -> Result<(), RadarError> {
    if let Some(radar_id) = rcv.parse_path() {
        if let Some(radar) = radars.get_by_key(radar_id) {
            // Mirror the REST PUT path's idle-exit. Any control written
            // over the WebSocket stream is also user interaction; without
            // this, a WS-only client (e.g. some MFD integrations) leaves
            // the Furuno receiver in soft-idle until the next 5 s tick.
            radar.wake_up();
            let control_value: ControlValue = rcv.into();
            radars.note_client_request(&radar.key(), &control_value);
            let result = radar
                .controls
                .process_client_request(control_value.clone(), reply_tx);

            if result.is_ok() {
                telemetry::note_control_ok(
                    &control_value.id.to_string(),
                    RadarIdentity::from(&radar),
                );
            }

            // Save persistence for controls that need it
            if result.is_ok() && control_needs_persistence(control_value.id) {
                radars.save_persistence(&radar.key());
            }

            result
        } else {
            log::warn!(
                "No radar '{}' active; ControlValue '{}' ignored",
                radar_id,
                message
            );
            Err(RadarError::NoSuchRadar(radar_id.to_string()))
        }
    } else {
        log::warn!("Cannot determine control from path '{}'; ignored", rcv.path);
        Err(RadarError::CannotParseControlId(rcv.path))
    }
}

async fn handle_subscription(
    socket: &mut WebSocket,
    radars: &SharedRadars,
    subscriptions: &mut ActiveSubscriptions,
    subscription: Subscription,
    meta_sent: &mut HashSet<String>,
    raised_error_alarms: &mut HashSet<String>,
) -> Result<(), RadarError> {
    let ais_subscribed = subscriptions.subscribe(subscription)?;
    send_all_subscribed(socket, radars, subscriptions, meta_sent).await?;
    send_standing_error_alarms(socket, radars, subscriptions, raised_error_alarms).await?;

    // If AIS was just subscribed, send all known AIS vessels
    if ais_subscribed {
        send_all_ais_vessels(socket).await?;
    }

    send_navigation(socket, subscriptions, |subs, path| {
        subs.is_subscribed_path(path, true)
    })
    .await?;

    Ok(())
}

/// Send navigation values as they stand, for the paths `due` picks out.
///
/// On subscribe that is every navigation path the client asked for, so it
/// doesn't have to wait for the next upstream change to receive a starting
/// value — position rarely changes when stationary, and without this a
/// freshly-connected client may see no position for minutes. On the periodic
/// tick it is the paths asked for on a `fixed` policy, which are answered from
/// the current value rather than from a change.
///
/// The paths handled here are the navigation paths `stream::is_navigation_path`
/// knows can be paced; the two lists say the same thing and have to keep
/// saying it. The active course rides along: it changes rarely, so a client
/// that subscribes needs it now, not at the next waypoint.
async fn send_navigation(
    socket: &mut WebSocket,
    subscriptions: &mut ActiveSubscriptions,
    due: fn(&mut ActiveSubscriptions, &str) -> bool,
) -> Result<(), RadarError> {
    let mut delta = SignalKDelta::new();

    if due(subscriptions, "navigation.position") {
        let (lat, lon) = navdata::get_position();
        if let (Some(lat), Some(lon)) = (lat, lon) {
            delta.add_position_update(lat, lon, "mayara");
        }
    }
    if due(subscriptions, "navigation.headingTrue")
        && let Some(h) = navdata::get_heading_true()
    {
        delta.add_navigation_update("navigation.headingTrue", h, "mayara");
    }
    if due(subscriptions, "navigation.headingMagnetic")
        && let Some(h) = navdata::get_heading_magnetic()
    {
        delta.add_navigation_update("navigation.headingMagnetic", h, "mayara");
    }
    if due(subscriptions, "navigation.courseOverGroundTrue")
        && let Some(cog) = navdata::get_cog()
    {
        delta.add_navigation_update("navigation.courseOverGroundTrue", cog, "mayara");
    }
    if due(subscriptions, "navigation.speedOverGround")
        && let Some(sog) = navdata::get_sog()
    {
        delta.add_navigation_update("navigation.speedOverGround", sog, "mayara");
    }
    for (path, value) in mayara::course::current() {
        if due(subscriptions, path) {
            delta.add_course_update(path, value, "signalk");
        }
    }

    if let Some(d) = delta.build() {
        send_message(socket, d).await?;
    }
    Ok(())
}

/// Everything a client is owed on this tick: the controls it subscribed to,
/// and the navigation values behind any `fixed` navigation subscription.
async fn send_periodic(
    socket: &mut WebSocket,
    radars: &SharedRadars,
    subscriptions: &mut ActiveSubscriptions,
    meta_sent: &mut HashSet<String>,
) -> Result<(), RadarError> {
    send_all_subscribed(socket, radars, subscriptions, meta_sent).await?;
    send_navigation(socket, subscriptions, ActiveSubscriptions::is_due_periodic).await
}

/// Tell the client of the radar errors that stand, as far as it subscribed
/// to them.
///
/// An error is announced when it appears, so a client that connects or
/// subscribes while one stands is told here. Only what it subscribed to:
/// the notification that clears the alarm reaches it on the same terms, and
/// an alarm it is never told the end of would stay raised. A radar need not
/// have reported its ranges to have reported an error.
async fn send_standing_error_alarms(
    socket: &mut WebSocket,
    radars: &SharedRadars,
    subscriptions: &mut ActiveSubscriptions,
    raised: &mut HashSet<String>,
) -> Result<(), RadarError> {
    if let Some(delta) = radars.standing_error_alarms(subscriptions) {
        delta.note_radar_error_alarms(raised);
        send_message(socket, delta).await?;
    }
    Ok(())
}

async fn send_all_subscribed(
    socket: &mut WebSocket,
    radars: &SharedRadars,
    subscriptions: &mut ActiveSubscriptions,
    meta_sent: &mut HashSet<String>,
) -> Result<(), RadarError> {
    let mut rcvs: Vec<RadarControlValue> = Vec::with_capacity(80);

    for radar in radars.get_active() {
        rcvs.append(&mut radar.controls.get_radar_control_values());
    }
    // Keep what the client is owed: the controls it named, on the terms it
    // named them on, plus everything its baseline carries (radar controls are
    // own-ship data, so `self` and `all` carry them all).
    rcvs.retain(|x| subscriptions.is_subscribed(x, true));
    log::debug!("Sending {} subscribed controls", rcvs.len());
    if !rcvs.is_empty() {
        let mut delta: SignalKDelta = SignalKDelta::new();
        delta.add_updates(rcvs);
        // A value means nothing without the definition that says what it is,
        // and a client subscribing after `subscribe=none` has been told
        // nothing yet — these are the first values it has seen.
        delta.add_meta_from_updates(radars, meta_sent);
        send_message(socket, delta.build().unwrap()).await?;
    }

    Ok(())
}

/// Send all known AIS vessels to the client
async fn send_all_ais_vessels(socket: &mut WebSocket) -> Result<(), RadarError> {
    if let Some(ais_store) = navdata::get_ais_store() {
        let vessels = ais_store.get_all_active();
        if !vessels.is_empty() {
            log::info!("Sending {} AIS vessels after subscription", vessels.len());
            // One delta per vessel: a Signal K delta carries a single context,
            // and each AIS vessel is its own context. This is mayara's
            // equivalent of the cached-value replay a Signal K server sends
            // when a client subscribes, so the client sees every known vessel
            // immediately rather than waiting for the next AIS report.
            for vessel in vessels {
                let sk_delta = SignalKDelta::for_ais_vessel(&vessel);
                if let Some(delta) = sk_delta.build() {
                    send_message(socket, delta).await?;
                }
            }
        }
    }
    Ok(())
}

#[derive(Serialize)]
struct SignalKHello {
    name: &'static str,
    version: &'static str,
    /// The self vessel's context, per the Signal K hello. Detected from the
    /// upstream server; falls back to `vessels.self` until a concrete URN
    /// arrives.
    #[serde(rename = "self")]
    self_context: String,
    #[serde(serialize_with = "to_rfc3339")]
    timestamp: Timestamp,
    roles: Vec<&'static str>,
    /// Identifies this run of the server. A client that reconnects and finds a
    /// different one knows the values it cached came from an instance that is
    /// gone, so anything the new one has not sent again may never arrive.
    #[serde(rename = "serverStartId")]
    server_start_id: &'static str,
}

/// A value that is the same for every hello this process sends and different
/// after a restart, which is all a client needs from it. Signal K leaves the
/// contents opaque; the pid and the moment it started are enough to tell two
/// runs apart without pulling in a UUID crate to say the same thing.
fn server_start_id() -> &'static str {
    static ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ID.get_or_init(|| {
        format!(
            "{:x}-{:x}",
            std::process::id(),
            Timestamp::now().as_nanosecond()
        )
    })
}

// Milliseconds and a `Z`: the form every other Signal K server sends, and
// therefore the one every client is known to read.
fn to_rfc3339<S>(dt: &Timestamp, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    serializer.serialize_str(&format!("{dt:.3}"))
}

async fn send_hello(socket: &mut WebSocket) -> Result<(), Error> {
    let message = SignalKHello {
        name: PROVIDER,
        version: VERSION,
        self_context: navdata::get_own_ship_context().unwrap_or_else(|| "vessels.self".to_string()),
        timestamp: Timestamp::now(),
        // Not "main": that is the vessel's primary server, and mayara is a
        // radar source that normally sits behind one.
        roles: vec!["master"],
        server_start_id: server_start_id(),
    };
    let message: String = serde_json::to_string(&message).unwrap();
    let ws_message = Message::Text(message.into());

    socket.send(ws_message).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn radar(name: &str) -> RadarApiV3 {
        RadarApiV3 {
            name: name.to_string(),
            brand: "Navico".to_string(),
            model: None,
            radar_ip_address: Ipv4Addr::new(10, 56, 0, 24),
            replay: false,
        }
    }

    /// Nothing but mayara's settings remembers the alignment of a radar that
    /// has no such setting, so a client's change has to be saved at once.
    #[test]
    fn a_changed_alignment_is_saved() {
        assert!(control_needs_persistence(ControlId::BearingAlignment));
        assert!(!control_needs_persistence(ControlId::Gain));
    }

    /// A tablet that uses a mayara which a chart plotter shares must not move
    /// the boat; the plotter itself may.
    #[test]
    fn only_this_computer_sends_the_navigation() {
        let client = |ip: &str| Client((ip.parse::<std::net::IpAddr>().unwrap(), 40000).into());
        let delta = r#"{"updates":[{"values":[{"path":"navigation.position",
            "value":{"latitude":53.2,"longitude":5.4}}]}]}"#;
        mayara::navdata::enable_parent_feed();

        assert!(take_delta(delta, client("::ffff:192.168.1.20")));
        assert_eq!(mayara::navdata::get_position(), (None, None));
        assert!(take_delta(delta, client("::ffff:127.0.0.1")));
        assert_eq!(mayara::navdata::get_position(), (Some(53.2), Some(5.4)));

        let request = r#"{"context":"vessels.self","subscribe":[]}"#;
        assert!(!take_delta(request, client("127.0.0.1")));
    }

    /// The status carries this server's clock, which stamps the spokes, so a
    /// client can tell how late spokes reach it.
    #[test]
    fn the_status_tells_the_server_time() {
        let before = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let status = ServerStatus::new(SettingsStorage::NotWanted, Vec::new());
        let after = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();

        assert!((before.as_millis() as u64..=after.as_millis() as u64).contains(&status.time));
        let json = serde_json::to_value(&status).unwrap();
        assert_eq!(json["time"], status.time);
    }

    /// Every answer of the route endpoint, the route or why there is none,
    /// says not to store it: the GUI reads the route again to pick up edits,
    /// and a stored failure would hide the route once it can be read.
    #[test]
    fn no_route_answer_is_stored() {
        for (route, status) in [
            (Ok(serde_json::json!({ "name": "r1" })), StatusCode::OK),
            (Err(RouteFetchError::BadId), StatusCode::BAD_REQUEST),
            (
                Err(RouteFetchError::NoUpstream),
                StatusCode::SERVICE_UNAVAILABLE,
            ),
            (Err(RouteFetchError::Upstream(404)), StatusCode::NOT_FOUND),
            (
                Err(RouteFetchError::Unreachable("refused".into())),
                StatusCode::BAD_GATEWAY,
            ),
            (
                Err(RouteFetchError::Switched),
                StatusCode::SERVICE_UNAVAILABLE,
            ),
        ] {
            let response = route_response("r1", route);
            assert_eq!(response.status(), status);
            assert_eq!(
                response.headers()[axum::http::header::CACHE_CONTROL],
                "no-store",
                "{status}"
            );
        }
    }

    /// A dual-range radar offers two entries, and clients that take the
    /// first one must get the same radar every time — otherwise the
    /// operator sees range A or range B for reasons they cannot observe.
    /// Issue #497.
    #[test]
    fn radars_are_listed_in_a_stable_order() {
        let mut radars = BTreeMap::new();
        // Inserted out of order: the response must not depend on this.
        radars.insert("nav1034B".to_string(), radar("HALO 034 B"));
        radars.insert("nav1034A".to_string(), radar("HALO 034 A"));

        let response = RadarsResponse {
            version: "3.4.0".to_string(),
            radars,
        };
        let json = serde_json::to_string(&response).unwrap();

        let a = json.find("nav1034A").expect("range A listed");
        let b = json.find("nav1034B").expect("range B listed");
        assert!(a < b, "radar ids must be serialised in order: {}", json);
    }
}
