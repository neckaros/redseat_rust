//! A plugin credential as gallery-dl options, every key under the site's
//! `extractor.<category>` (a key without it would apply to every site):
//!
//! - cookies (`CredentialType::Cookies`): written to
//!   `<server config>/gallery-dl/cookies/<credential id>.txt` when they changed, passed
//!   as `cookies`, with the browser's `user-agent` (`settings.userAgent`);
//! - a password: `username` and `password`;
//! - a token: `api-key`.
//!
//! gallery-dl doesn't write cookies back in `-j` mode: the file stays what the
//! credential holds.

use rs_plugin_common_interfaces::{
    CredentialType, PluginCredential, domain::gallery_dl::GalleryDlSite,
};
use tokio::fs;

use super::{GalleryDlResult, sites};
use crate::server::get_server_file_path_array;

/// Expiry of the cookies made from a cookie header (2038-01-01): gallery-dl drops a
/// cookie without one.
const COOKIE_EXPIRY: i64 = 2_145_916_800;

/// The options of the credential for the site. `file_id` names its cookies file (the
/// credential's id); the caller holds the site's turn, which guards that file.
pub async fn credential_options(
    site: &GalleryDlSite,
    credential: Option<&PluginCredential>,
    file_id: &str,
) -> GalleryDlResult<Vec<(String, String)>> {
    let Some(credential) = credential else {
        return Ok(vec![]);
    };
    let key = |name: &str| format!("extractor.{}.{}", site.category, name);
    let secret = credential
        .password
        .clone()
        .or_else(|| credential.login.clone())
        .filter(|secret| !secret.trim().is_empty());
    Ok(match &credential.kind {
        CredentialType::Cookies { .. } => {
            let Some(cookies) = secret else {
                return Ok(vec![]);
            };
            let path = cookies_path(file_id).await?;
            write_if_changed(&path, &netscape_cookies(&cookies, site)).await?;
            let mut options = vec![(key("cookies"), path.to_string_lossy().to_string())];
            if let Some(agent) = credential
                .settings
                .get("userAgent")
                .and_then(|agent| agent.as_str())
                .filter(|agent| !agent.is_empty())
            {
                options.push((key("user-agent"), agent.to_string()));
            }
            options
        }
        CredentialType::Password => [
            credential
                .login
                .clone()
                .map(|login| (key("username"), login)),
            credential
                .password
                .clone()
                .map(|password| (key("password"), password)),
        ]
        .into_iter()
        .flatten()
        .collect(),
        CredentialType::Token => secret
            .map(|token| (key("api-key"), token))
            .into_iter()
            .collect(),
        CredentialType::Url | CredentialType::Oauth { .. } => vec![],
    })
}

/// Deletes the cookies file of a credential removed: its session stays on no disk.
pub async fn remove_cookies(credential_id: &str) -> GalleryDlResult<()> {
    let path = cookies_path(credential_id).await?;
    match fs::remove_file(&path).await {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

async fn cookies_path(file_id: &str) -> GalleryDlResult<std::path::PathBuf> {
    let name: String = file_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    Ok(get_server_file_path_array(vec!["gallery-dl", "cookies", &format!("{name}.txt")]).await?)
}

async fn write_if_changed(path: &std::path::Path, content: &str) -> GalleryDlResult<()> {
    if fs::read_to_string(path).await.ok().as_deref() != Some(content) {
        fs::write(path, content).await?;
    }
    Ok(())
}

/// Cookies as Netscape cookies.txt text: as they are when they already are, else a
/// cookie header (`name=value; name2=value2`) made into a line per cookie for each of
/// the site's domains (and their subdomains).
pub fn netscape_cookies(cookies: &str, site: &GalleryDlSite) -> String {
    let is_netscape = cookies.trim_start().starts_with('#')
        || cookies.lines().any(|line| line.split('\t').count() >= 7);
    if is_netscape {
        return cookies.to_string();
    }
    let mut hosts: Vec<String> = site
        .domains
        .iter()
        .filter_map(|domain| sites::url_host(domain))
        .map(|host| sites::base_host(&host).to_string())
        .collect();
    hosts.dedup();
    let mut text = String::from("# Netscape HTTP Cookie File\n");
    for pair in cookies.split(';') {
        let Some((name, value)) = pair.split_once('=') else {
            continue;
        };
        let (name, value) = (name.trim(), value.trim());
        if name.is_empty() {
            continue;
        }
        for host in &hosts {
            text.push_str(&format!(
                ".{host}\tTRUE\t/\tTRUE\t{COOKIE_EXPIRY}\t{name}\t{value}\n"
            ));
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn twitter() -> GalleryDlSite {
        GalleryDlSite {
            category: "twitter".into(),
            domains: vec!["https://x.com/".into(), "https://twitter.com/".into()],
            ..Default::default()
        }
    }

    #[test]
    fn a_cookie_header_becomes_netscape_lines_for_each_domain() {
        assert_eq!(
            netscape_cookies("auth_token=abc; ct0=d=e;", &twitter()),
            "# Netscape HTTP Cookie File\n\
             .x.com\tTRUE\t/\tTRUE\t2145916800\tauth_token\tabc\n\
             .twitter.com\tTRUE\t/\tTRUE\t2145916800\tauth_token\tabc\n\
             .x.com\tTRUE\t/\tTRUE\t2145916800\tct0\td=e\n\
             .twitter.com\tTRUE\t/\tTRUE\t2145916800\tct0\td=e\n"
        );
        let instagram = GalleryDlSite {
            domains: vec!["https://www.instagram.com/".into()],
            ..Default::default()
        };
        assert!(netscape_cookies("sessionid=1", &instagram).contains(".instagram.com\tTRUE"));
    }

    #[test]
    fn netscape_cookies_are_kept_as_they_are() {
        let text = ".x.com\tTRUE\t/\tTRUE\t0\tauth_token\tabc\n";
        assert_eq!(netscape_cookies(text, &twitter()), text);
        let text = "# Netscape HTTP Cookie File\n";
        assert_eq!(netscape_cookies(text, &twitter()), text);
    }
}
