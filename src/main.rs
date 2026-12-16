#![warn(clippy::pedantic)]

use std::{
    collections::HashMap,
    str::FromStr,
    sync::{OnceLock, RwLock},
    time::Duration,
};

use arrayvec::ArrayVec;
use axum::extract::Path;
use reqwest::header::InvalidHeaderValue;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

mod macros;
mod patreon;
mod serde_as_str;
mod stripe;

#[derive(serde::Deserialize, serde::Serialize, Clone, Copy, PartialEq, Eq, Hash)]
#[serde(transparent)]
struct DiscordUserId(u64);

impl std::fmt::Display for DiscordUserId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

#[derive(Clone, serde::Deserialize, serde::Serialize)]
struct AuthConfig {
    access_token: Box<str>,
    refresh_token: Box<str>,
    client_id: Box<str>,
    client_secret: Box<str>,
}

#[derive(serde::Deserialize, serde::Serialize)]
struct Config {
    #[serde(with = "serde_as_str")]
    campaign_id: u64,
    #[serde(with = "serde_as_str")]
    basic_tier_id: u32,
    #[serde(with = "serde_as_str")]
    extra_tier_id: u32,
    bind_address: std::net::SocketAddr,
    #[serde(default)]
    preset_members: Vec<DiscordUserId>,

    #[serde(rename = "Authentication")]
    auth: RwLock<AuthConfig>,
}

struct State {
    members: std::sync::RwLock<HashMap<DiscordUserId, std::num::Saturating<u8>>>,
    refresh_task: tokio::sync::mpsc::Sender<()>,
    reqwest: reqwest::Client,
    stripe: ::stripe::Client,
    config: Config,
}

static STATE: OnceLock<State> = OnceLock::new();

#[derive(serde::Deserialize)]
struct FetchMember {
    member_id: DiscordUserId,
}

async fn fetch_member(Path(payload): Path<FetchMember>) -> impl axum::response::IntoResponse {
    let state = STATE.get().unwrap();
    let members = state.members.read().expect("poison");

    axum::Json(members.get(&payload.member_id).copied())
}

async fn fetch_members() -> impl axum::response::IntoResponse {
    let state = STATE.get().unwrap();
    let members = state.members.read().expect("poison");

    axum::Json(members.clone())
}

#[derive(serde::Serialize)]
enum PaymentLinkKind {
    Stripe,
    Patreon,
}

#[derive(serde::Serialize)]
struct PaymentLink {
    title: &'static str,
    kind: PaymentLinkKind,
    link: std::borrow::Cow<'static, str>,
}

async fn fetch_links(Path(user_id): Path<DiscordUserId>) -> axum::Json<ArrayVec<PaymentLink, 2>> {
    let state = STATE.get().unwrap();

    let mut payment_links = ArrayVec::new();
    payment_links.push(PaymentLink {
        title: "Patreon - Higher Fees",
        kind: PaymentLinkKind::Patreon,
        link: "https://www.patreon.com/c/Gnome_the_Bot_Maker".into(),
    });

    match stripe::create_payment_link(&state.stripe, user_id).await {
        Ok(link) => payment_links.push(PaymentLink {
            title: "Stripe - More Customisation",
            kind: PaymentLinkKind::Stripe,
            link: link.into(),
        }),
        Err(err) => tracing::error!("Failed to create payment link: {err:?}"),
    }

    axum::Json(payment_links)
}

async fn refresh_members() {
    let state = STATE.get().unwrap();
    state.refresh_task.send(()).await.unwrap();
}

#[tokio::main]
async fn main() -> Result<(), StartupError> {
    let fmt_layer = tracing_subscriber::fmt::layer();
    let filter = tracing_subscriber::filter::LevelFilter::from_str(
        &std::env::var("LOG_LEVEL").unwrap_or_else(|_| String::from("INFO")),
    )?;

    tracing_subscriber::registry()
        .with(fmt_layer)
        .with(filter)
        .init();

    let config: Config = toml::from_str(&std::fs::read_to_string("config.toml")?)?;
    let bind_address = config.bind_address;

    let reqwest = reqwest::Client::builder()
        .user_agent("Discord-TTS/premium-service")
        .build()?;

    let state = State {
        config,
        reqwest,
        members: std::sync::RwLock::new(HashMap::new()),
        stripe: ::stripe::Client::new(""),
        refresh_task: {
            let (tx, mut rx) = tokio::sync::mpsc::channel(1);

            tokio::spawn(async move {
                let mut interval = tokio::time::interval(Duration::from_hours(1));
                loop {
                    tokio::select!(
                        // Wait for the interval to tick...
                        _ = interval.tick() => {},
                        // or a message to be recieved...
                        msg = rx.recv() => {
                            // as long as the message is not none, as that means shutdown.
                            if msg.is_none() {
                                break
                            }
                        }
                    );

                    match fill_members().await {
                        Ok(len) => tracing::info!("Refreshed {len} members"),
                        Err(err) => tracing::error!("{err:?}"),
                    }
                }
            });
            tx
        },
    };

    STATE.set(state).is_err().then(|| unreachable!());

    // fill_members().await?;

    let app = axum::Router::new()
        .route("/members/{member_id}", axum::routing::get(fetch_member))
        .route("/links/{member_id}", axum::routing::get(fetch_links))
        .route("/refresh", axum::routing::post(refresh_members))
        .route("/members", axum::routing::get(fetch_members));

    tracing::info!("Binding to {bind_address}!");

    let listener = tokio::net::TcpListener::bind(bind_address).await?;
    axum::serve(listener, app.into_make_service())
        .with_graceful_shutdown(async { drop(tokio::signal::ctrl_c().await) })
        .await?;

    Ok(())
}

async fn fill_members() -> Result<usize, FillError> {
    let state = STATE.get().unwrap();
    let mut members = {
        let members = state.members.read().expect("poison");
        HashMap::with_capacity(members.len())
    };

    let (patreon_members, stripe_members) = tokio::try_join!(
        patreon::retrieve_patreon_members(&state.reqwest, &state.config),
        stripe::retrieve_stripe_members(&state.stripe)
    )?;

    for member in &state.config.preset_members {
        members.insert(*member, std::num::Saturating(u8::MAX));
    }

    for new_members in [patreon_members, stripe_members] {
        for (member, guild_count) in new_members {
            *members.entry(member).or_default() += guild_count;
        }
    }

    let len = members.len();
    *state.members.write().expect("poison") = members;
    Ok(len)
}

#[derive(Debug, thiserror::Error)]
enum FillError {
    #[error("JSON Error: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("Reqwest Error: {0}")]
    Reqwest(#[from] reqwest::Error),
    #[error("URL Error: {0}")]
    Url(#[from] url::ParseError),
    #[error("Config Serialisation Error: {0}")]
    Toml(#[from] toml::ser::Error),
    #[error("Config Write Error: {0}")]
    IoWrite(#[from] std::io::Error),
    #[error("Stripe Error: {0}")]
    StripeError(#[from] ::stripe::StripeError),
    #[error("{0}")]
    InvalidAccessToken(#[from] InvalidHeaderValue),
}

#[derive(thiserror::Error, Debug)]
enum StartupError {
    #[error("Initial Fill Error: {0}")]
    InitialFill(#[from] FillError),
    #[error("Reqwest Init Error: {0}")]
    Reqwest(#[from] reqwest::Error),
    #[error("Port Binding error: {0}")]
    Bind(#[from] std::io::Error),
    #[error("Axum Error: {0}")]
    Axum(#[from] axum::Error),
    #[error("Config Parse Error: {0}")]
    Toml(#[from] toml::de::Error),
    #[error("Log Level Parse Error: {0}")]
    Tracing(#[from] tracing::metadata::ParseLevelFilterError),
}
