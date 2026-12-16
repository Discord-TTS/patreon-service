use std::time::Duration;

use aformat::{aformat, astr, ArrayString};
use axum::http::{HeaderMap, HeaderValue};
use reqwest::{header::InvalidHeaderValue, StatusCode};

use crate::{
    patreon::models::{RawPatreonError, RawPatreonOAuth2Response, RawPatreonRateLimit},
    AuthConfig, Config, DiscordUserId, FillError,
};

mod models;

#[derive(Clone, Copy)]
enum PatreonTier {
    Basic = 2,
    Extra = 5,
}

fn base_url() -> ArrayString<37> {
    astr!("https://www.patreon.com/api/oauth2/v2")
}

fn headers_from_token(access_token: &str) -> Result<HeaderMap, InvalidHeaderValue> {
    Ok(HeaderMap::from_iter([(
        reqwest::header::AUTHORIZATION,
        HeaderValue::from_bytes(format!("Bearer {access_token}").as_ref())?,
    )]))
}

fn check_tier(member: &models::RawPatreonMember, tier_id: u32) -> bool {
    member
        .relationships
        .currently_entitled_tiers
        .data
        .iter()
        .any(|tier| tier.id == tier_id)
}

fn get_member_tier(
    config: &Config,
    member: &models::RawPatreonMember,
    user: &models::RawPatreonUser,
) -> Option<(DiscordUserId, Option<PatreonTier>)> {
    let socials = user.attributes.social_connections.as_ref()?;
    let user_id = socials.discord.as_ref()?.user_id.as_ref()?;

    let tier = if check_tier(member, config.extra_tier_id) {
        Some(PatreonTier::Extra)
    } else if check_tier(member, config.basic_tier_id) {
        Some(PatreonTier::Basic)
    } else {
        None
    };

    Some((DiscordUserId(user_id.0), tier))
}

async fn handle_token_reset(
    reqwest: &reqwest::Client,
    config: &Config,
    auth_config: &mut AuthConfig,
) -> Result<(), FillError> {
    #[derive(serde::Serialize)]
    struct OAuthParams<'a> {
        grant_type: &'a str,
        refresh_token: &'a str,
        client_id: &'a str,
        client_secret: &'a str,
    }

    let url = "https://www.patreon.com/api/oauth2/token";
    let query = OAuthParams {
        grant_type: "refresh_token",
        client_id: &auth_config.client_id,
        client_secret: &auth_config.client_secret,
        refresh_token: &auth_config.refresh_token,
    };

    let resp = reqwest.post(url).query(&query).send().await?;
    let resp: RawPatreonOAuth2Response = resp.error_for_status()?.json().await?;

    auth_config.refresh_token = resp.refresh_token;
    auth_config.access_token = resp.access_token;

    *config.auth.write().expect("poison") = auth_config.clone();
    tokio::fs::write("config.toml", toml::to_string_pretty(config)?).await?;
    Ok(())
}

async fn handle_rate_limit(resp: reqwest::Response) -> Result<(), FillError> {
    let resp_text = resp.text().await?;
    let [RawPatreonRateLimit {
        retry_after_seconds,
    }] = serde_json::from_str::<RawPatreonError>(&resp_text)?.errors;

    tracing::info!("Rate limited, waiting for {retry_after_seconds} seconds");
    tokio::time::sleep(Duration::from_secs(retry_after_seconds.into())).await;
    Ok(())
}

pub async fn retrieve_patreon_members(
    reqwest: &'static reqwest::Client,
    config: &'static Config,
) -> Result<Vec<(DiscordUserId, u8)>, FillError> {
    let mut auth_config = config.auth.read().unwrap().clone();
    let mut url = reqwest::Url::parse(&aformat!(
        "{}/campaigns/{}/members",
        base_url(),
        config.campaign_id
    ))?;

    url.query_pairs_mut()
        .append_pair("page[count]", "1000")
        .append_pair("fields[user]", "social_connections")
        .append_pair("include", "user,currently_entitled_tiers")
        .finish();

    let mut next_cursor = Some(ArrayString::new());
    let mut headers = headers_from_token(&auth_config.access_token)?;

    let mut members = Vec::new();
    while let Some(cursor) = next_cursor {
        let resp = loop {
            let mut url = url.clone();
            url.query_pairs_mut().append_pair("page[cursor]", &cursor);

            let resp = reqwest.get(url).headers(headers.clone()).send().await?;
            match resp.status() {
                StatusCode::OK => break resp.text().await?,
                StatusCode::UNAUTHORIZED => {
                    tracing::info!("Access token is invalid, refreshing...");
                    handle_token_reset(reqwest, config, &mut auth_config).await?;
                    headers = headers_from_token(&auth_config.access_token)?;
                    tracing::info!("Refreshed token and written back to config file");
                }
                StatusCode::TOO_MANY_REQUESTS => handle_rate_limit(resp).await?,
                _ => return Err(resp.error_for_status().unwrap_err().into()),
            }
        };

        let resp: models::RawPatreonResponse = serde_json::from_str(&resp)?;

        members.extend(resp.data.into_iter().filter_map(|member| {
            let user_id = &member.relationships.user.data.id;
            let user = resp.included.iter().find(|u| &u.id == user_id).unwrap();

            get_member_tier(config, &member, user)
                .and_then(|(discord_id, tier)| tier.map(|tier| (discord_id, tier as u8)))
        }));

        next_cursor = resp
            .meta
            .pagination
            .cursors
            .and_then(|cursors| cursors.next);
    }

    Ok(members)
}
