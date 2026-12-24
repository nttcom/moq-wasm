use crate::pull::onvif::{onvif_client::OnvifClient, onvif_requests, ptz_config::find_text};
use anyhow::{Result, anyhow};
use roxmltree::Document;

pub(crate) struct ProfileSummary {
    pub(crate) token: String,
    pub(crate) name: Option<String>,
    pub(crate) ptz_config: Option<String>,
}

pub(crate) async fn fetch(onvif: &OnvifClient) -> Result<Vec<ProfileSummary>> {
    let cmd = onvif_requests::get_profiles();
    let body = onvif.send_media(&cmd).await?;
    let profiles = extract_profiles(&body)?;
    tracing::debug!(profiles = profiles.len(), "GetProfiles returned profiles");
    Ok(profiles)
}

fn extract_profiles(body: &str) -> Result<Vec<ProfileSummary>> {
    let doc = Document::parse(body).map_err(|err| anyhow!("invalid profiles XML: {err}"))?;
    let mut profiles = Vec::new();
    for profile in doc
        .descendants()
        .filter(|node| node.has_tag_name("Profiles"))
    {
        let token = match profile.attribute("token") {
            Some(token) => token.to_string(),
            None => {
                tracing::warn!("GetProfiles profile token missing");
                continue;
            }
        };
        profiles.push(ProfileSummary {
            token,
            name: find_text(profile, "Name"),
            ptz_config: profile
                .descendants()
                .find(|node| node.has_tag_name("PTZConfiguration"))
                .and_then(|node| node.attribute("token"))
                .map(str::to_string),
        });
    }
    if profiles.is_empty() {
        return Err(anyhow!("Profiles not found"));
    }
    Ok(profiles)
}
