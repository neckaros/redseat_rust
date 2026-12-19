//! A plugin credential as gallery-dl options of the site (a run puts them under
//! `extractor.<category>`: a key without the site would apply to every site):
//!
//! - cookies (`CredentialType::Cookies`): written to
//!   `<server config>/gallery-dl/cookies/<credential id>/<category>.txt` when they
//!   changed (a cookie header gives each site its own domains), passed as `cookies`,
//!   with the browser's `user-agent` (`settings.userAgent`);
//! - the server's session of the link's host (a site's anti-bot check passed in a
//!   browser), given by the caller: its cookies added to the credential's in the same
//!   file (`<category>` folder without credential), its `user-agent` instead of any;
//! - a password: `username` and `password`;
//! - a token: `api-key`.
//!
//! gallery-dl never writes cookies back to this file (`-j` mode doesn't export them, a
//! run keeping its cookies exports them to its own folder): the file stays what the
//! credential holds. Every run writes its file again (or removes it when it has no
//! cookies); a session removed removes at once the files holding cookies of its
//! domain ([`remove_domain_cookies`]).

use nanoid::nanoid;
use rs_plugin_common_interfaces::{
    CredentialType, PluginCredential,
    domain::{blocker::SiteSession, gallery_dl::GalleryDlSite},
    request::RsCookie,
};
use tokio::fs;

use super::{GalleryDlResult, sites};
use crate::server::{get_server_file_path_array, get_server_local_path};

/// Expiry of the cookies made from a cookie header (2038-01-01): gallery-dl drops a
/// cookie without one.
const COOKIE_EXPIRY: i64 = 2_145_916_800;

/// The options of the credential for the site, by name, with the server's session of
/// the link's host (`session`) when it has one: its cookies added to the credential's
/// (one of the credential's with the same name and domain wins), its user agent instead
/// of the credential's. `file_id` names the folder of its cookies files (the
/// credential's id); the caller holds the site's turn, which guards the site's file.
pub async fn credential_options(
    site: &GalleryDlSite,
    credential: Option<&PluginCredential>,
    file_id: &str,
    session: Option<&SiteSession>,
) -> GalleryDlResult<Vec<(String, String)>> {
    let (mut cookies, mut options) = match credential {
        Some(credential) => credential_values(site, credential),
        None => (None, vec![]),
    };
    if let Some(session) = session {
        cookies = Some(with_session_cookies(cookies.as_deref(), &session.cookies));
        options.retain(|(name, _)| name != "user-agent");
        options.push(("user-agent".to_string(), session.user_agent.clone()));
    }
    match cookies {
        Some(cookies) => {
            let path = cookies_path(file_id, &site.category).await?;
            write_if_changed(&path, &cookies).await?;
            options.insert(
                0,
                ("cookies".to_string(), path.to_string_lossy().to_string()),
            );
        }
        // No cookies: the file a former run left goes (a credential's cookies or a
        // session removed since). No folder is made for it.
        None => {
            let path = get_server_local_path()
                .await?
                .join("gallery-dl")
                .join("cookies");
            let path = path
                .join(file_name_part(file_id))
                .join(cookies_file_name(&site.category));
            match fs::remove_file(&path).await {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    return Err(error.into());
                }
                _ => {}
            }
        }
    }
    Ok(options)
}

/// The credential's cookies (Netscape text), when it holds some, and its other options.
fn credential_values(
    site: &GalleryDlSite,
    credential: &PluginCredential,
) -> (Option<String>, Vec<(String, String)>) {
    let secret = credential
        .password
        .clone()
        .or_else(|| credential.login.clone())
        .filter(|secret| !secret.trim().is_empty());
    match &credential.kind {
        CredentialType::Cookies { .. } => {
            let Some(cookies) = secret else {
                return (None, vec![]);
            };
            let agent = credential
                .settings
                .get("userAgent")
                .and_then(|agent| agent.as_str())
                .filter(|agent| !agent.is_empty())
                .map(|agent| ("user-agent".to_string(), agent.to_string()));
            (
                Some(netscape_cookies(&cookies, site)),
                agent.into_iter().collect(),
            )
        }
        CredentialType::Password => (
            None,
            [
                credential
                    .login
                    .clone()
                    .map(|login| ("username".to_string(), login)),
                credential
                    .password
                    .clone()
                    .map(|password| ("password".to_string(), password)),
            ]
            .into_iter()
            .flatten()
            .collect(),
        ),
        CredentialType::Token => (
            None,
            secret
                .map(|token| ("api-key".to_string(), token))
                .into_iter()
                .collect(),
        ),
        CredentialType::Url | CredentialType::Oauth { .. } => (None, vec![]),
    }
}

/// The Netscape cookies text with a session's cookies added: those whose name and
/// domain (without leading dot or case) no line of `cookies` has. A session's cookie
/// without expiry, or with one that isn't a positive time (`0`: a browser's session
/// cookie), gets [`COOKIE_EXPIRY`] (gallery-dl drops it otherwise).
pub fn with_session_cookies(cookies: Option<&str>, session: &[RsCookie]) -> String {
    let domain = |domain: &str| domain.trim().trim_start_matches('.').to_ascii_lowercase();
    let mut text = cookies
        .unwrap_or("# Netscape HTTP Cookie File\n")
        .to_string();
    let present: Vec<(String, String)> = text
        .lines()
        .map(|line| line.strip_prefix("#HttpOnly_").unwrap_or(line))
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| {
            let fields: Vec<&str> = line.split('\t').collect();
            (fields.len() >= 7).then(|| (domain(fields[0]), fields[5].to_string()))
        })
        .collect();
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    for cookie in session {
        let key = (domain(&cookie.domain), cookie.name.clone());
        if present.contains(&key) {
            continue;
        }
        let cookie_domain = cookie.domain.trim();
        let subdomains = if cookie_domain.starts_with('.') {
            "TRUE"
        } else {
            "FALSE"
        };
        let path = if cookie.path.is_empty() {
            "/"
        } else {
            &cookie.path
        };
        let secure = if cookie.secure { "TRUE" } else { "FALSE" };
        let expiry = cookie
            .expiration
            .filter(|expiration| expiration.is_finite() && *expiration >= 1.0)
            .map(|expiration| expiration as i64)
            .unwrap_or(COOKIE_EXPIRY);
        text.push_str(&format!(
            "{cookie_domain}\t{subdomains}\t{path}\t{secure}\t{expiry}\t{}\t{}\n",
            cookie.name, cookie.value
        ));
    }
    text
}

/// Deletes the cookies files of a credential removed (its folder): its session stays
/// on no disk.
pub async fn remove_cookies(credential_id: &str) -> GalleryDlResult<()> {
    let folder = get_server_file_path_array(vec![
        "gallery-dl",
        "cookies",
        &file_name_part(credential_id),
    ])
    .await?;
    match fs::remove_dir_all(&folder).await {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

/// Deletes the cookies files holding a cookie of `domain` or of one of its subdomains
/// (a site session removed): its cookies stay on no disk. The next run of their site
/// writes its file again, from its credential (and a session it has then). A file
/// that can't be read or deleted (a run reading it) is logged and left to that run.
pub async fn remove_domain_cookies(domain: &str) -> GalleryDlResult<()> {
    let root = get_server_local_path()
        .await?
        .join("gallery-dl")
        .join("cookies");
    remove_domain_cookies_in(&root, domain).await
}

async fn remove_domain_cookies_in(root: &std::path::Path, domain: &str) -> GalleryDlResult<()> {
    let mut folders = match fs::read_dir(root).await {
        Ok(folders) => folders,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    while let Some(folder) = folders.next_entry().await? {
        if !folder.file_type().await?.is_dir() {
            continue;
        }
        let mut files = fs::read_dir(folder.path()).await?;
        while let Some(file) = files.next_entry().await? {
            let path = file.path();
            if path.extension().and_then(|extension| extension.to_str()) != Some("txt") {
                continue;
            }
            let outcome = match fs::read_to_string(&path).await {
                Ok(text) if has_domain_cookie(&text, domain) => fs::remove_file(&path).await,
                Ok(_) => Ok(()),
                Err(error) => Err(error),
            };
            match outcome {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    crate::tools::log::log_error(
                        crate::tools::log::LogServiceType::Plugin,
                        format!("Unable to remove the cookies of {domain} in {path:?}: {error}"),
                    );
                }
                _ => {}
            }
        }
    }
    Ok(())
}

/// Whether a Netscape cookies text has a cookie of `domain` or of one of its subdomains.
fn has_domain_cookie(text: &str, domain: &str) -> bool {
    text.lines()
        .map(|line| line.strip_prefix("#HttpOnly_").unwrap_or(line))
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| line.split('\t').next())
        .map(|host| {
            let host = host.trim().trim_start_matches('.').to_ascii_lowercase();
            host.strip_suffix('.').map(str::to_string).unwrap_or(host)
        })
        .any(|host| host == domain || host.ends_with(&format!(".{domain}")))
}

/// `cookies/<credential id>/<category>.txt` (the category is valid: see
/// [`sites::valid_category`]).
async fn cookies_path(file_id: &str, category: &str) -> GalleryDlResult<std::path::PathBuf> {
    Ok(get_server_file_path_array(vec![
        "gallery-dl",
        "cookies",
        &file_name_part(file_id),
        &cookies_file_name(category),
    ])
    .await?)
}

fn cookies_file_name(category: &str) -> String {
    format!("{}.txt", file_name_part(category))
}

/// A name safe in a path: ASCII letters, digits, `-`, `_` and `.` kept, `..` never.
fn file_name_part(name: &str) -> String {
    let name: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    name.replace("..", "__")
}

/// Writes the file when its content differs: a temporary file beside it, then moved in
/// place (a run never reads half a file), readable by the server's user only on unix.
async fn write_if_changed(path: &std::path::Path, content: &str) -> GalleryDlResult<()> {
    if fs::read_to_string(path).await.ok().as_deref() == Some(content) {
        return Ok(());
    }
    let temporary = path.with_extension(format!("{}.tmp", nanoid!()));
    write_private(&temporary, content.as_bytes()).await?;
    if let Err(error) = fs::rename(&temporary, path).await {
        let _ = fs::remove_file(&temporary).await;
        return Err(error.into());
    }
    Ok(())
}

/// Creates (or replaces) a file only the server's user reads on unix (0600).
pub async fn write_private(path: &std::path::Path, content: &[u8]) -> GalleryDlResult<()> {
    use tokio::io::AsyncWriteExt;
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(path).await?;
    file.write_all(content).await?;
    file.flush().await?;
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
    fn cookies_files_are_named_by_site_in_a_folder_per_credential() {
        assert_eq!(cookies_file_name("twitter"), "twitter.txt");
        assert_eq!(cookies_file_name("mastodon.social"), "mastodon.social.txt");
        assert_eq!(file_name_part("a/../b"), "a____b");
        assert_eq!(file_name_part("Ab-1_c"), "Ab-1_c");
    }

    #[tokio::test]
    async fn a_changed_file_is_replaced_whole() {
        let folder = std::env::temp_dir().join(format!("rs-gdl-cookies-{}", nanoid!()));
        fs::create_dir_all(&folder).await.unwrap();
        let path = folder.join("twitter.txt");
        write_if_changed(&path, "one").await.unwrap();
        write_if_changed(&path, "two").await.unwrap();
        assert_eq!(fs::read_to_string(&path).await.unwrap(), "two");
        let mut entries = fs::read_dir(&folder).await.unwrap();
        let mut names = vec![];
        while let Some(entry) = entries.next_entry().await.unwrap() {
            names.push(entry.file_name().to_string_lossy().to_string());
        }
        // No temporary file left.
        assert_eq!(names, ["twitter.txt"]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).await.unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let _ = fs::remove_dir_all(&folder).await;
    }

    #[test]
    fn netscape_cookies_are_kept_as_they_are() {
        let text = ".x.com\tTRUE\t/\tTRUE\t0\tauth_token\tabc\n";
        assert_eq!(netscape_cookies(text, &twitter()), text);
        let text = "# Netscape HTTP Cookie File\n";
        assert_eq!(netscape_cookies(text, &twitter()), text);
    }

    #[test]
    fn a_session_adds_its_cookies_to_the_credential_ones() {
        let cookie = |domain: &str, name: &str, expiration: Option<f64>| RsCookie {
            domain: domain.into(),
            name: name.into(),
            value: "session".into(),
            path: "/".into(),
            secure: true,
            expiration,
            ..Default::default()
        };
        let session = [
            cookie(".a.example", "sid", None),
            cookie(".a.example", "clearance", Some(1_900_000_000.0)),
            cookie("b.example", "sid", None),
        ];
        let credential = "# Netscape HTTP Cookie File\n\
                          #HttpOnly_A.example\tFALSE\t/\tTRUE\t0\tsid\tmine";
        assert_eq!(
            with_session_cookies(Some(credential), &session),
            "# Netscape HTTP Cookie File\n\
             #HttpOnly_A.example\tFALSE\t/\tTRUE\t0\tsid\tmine\n\
             .a.example\tTRUE\t/\tTRUE\t1900000000\tclearance\tsession\n\
             b.example\tFALSE\t/\tTRUE\t2145916800\tsid\tsession\n"
        );
        assert_eq!(
            with_session_cookies(None, &session[..1]),
            "# Netscape HTTP Cookie File\n\
             .a.example\tTRUE\t/\tTRUE\t2145916800\tsid\tsession\n"
        );
        // A domain with spaces is written trimmed, its leading dot read once trimmed.
        assert_eq!(
            with_session_cookies(None, &[cookie(" .a.example ", "sid", None)]),
            "# Netscape HTTP Cookie File\n\
             .a.example\tTRUE\t/\tTRUE\t2145916800\tsid\tsession\n"
        );
    }

    #[test]
    fn a_session_cookie_of_the_browser_gets_the_far_expiry() {
        let cookie = |expiration: Option<f64>| RsCookie {
            domain: ".a.example".into(),
            name: "sid".into(),
            value: "s".into(),
            path: "/".into(),
            expiration,
            ..Default::default()
        };
        for expiration in [
            None,
            Some(0.0),
            Some(-1.0),
            Some(0.5),
            Some(f64::NAN),
            Some(f64::INFINITY),
        ] {
            assert_eq!(
                with_session_cookies(None, &[cookie(expiration)]),
                "# Netscape HTTP Cookie File\n\
                 .a.example\tTRUE\t/\tFALSE\t2145916800\tsid\ts\n",
                "{expiration:?}"
            );
        }
        assert!(
            with_session_cookies(None, &[cookie(Some(1_900_000_000.0))]).contains("\t1900000000\t")
        );
    }

    #[tokio::test]
    async fn a_removed_domain_takes_the_cookies_files_holding_its_cookies() {
        let root = std::env::temp_dir().join(format!("rs-gdl-domain-cookies-{}", nanoid!()));
        let write = |folder: &str, file: &str, text: &str| {
            let folder = root.join(folder);
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(folder.join(file), text).unwrap();
        };
        let header = "# Netscape HTTP Cookie File\n";
        write(
            "credential",
            "site.txt",
            &format!("{header}.a.example\tTRUE\t/\tTRUE\t0\tsid\ts\n"),
        );
        write(
            "credential",
            "other.txt",
            &format!("{header}.other.example\tTRUE\t/\tTRUE\t0\tsid\ts\n"),
        );
        write(
            "site",
            "site.txt",
            &format!("{header}#HttpOnly_WWW.A.example\tFALSE\t/\tTRUE\t0\tsid\ts\n"),
        );
        write(
            "site",
            "near.txt",
            &format!("{header}.xa.example\tTRUE\t/\tTRUE\t0\tsid\ts\n"),
        );
        write("site", "notes.md", ".a.example\tTRUE\t/\tTRUE\t0\tsid\ts\n");
        remove_domain_cookies_in(&root, "a.example").await.unwrap();
        let exists = |folder: &str, file: &str| root.join(folder).join(file).exists();
        assert!(!exists("credential", "site.txt"));
        assert!(!exists("site", "site.txt"));
        // Another domain, a name that only ends like it, or not a cookies file: kept.
        assert!(exists("credential", "other.txt"));
        assert!(exists("site", "near.txt"));
        assert!(exists("site", "notes.md"));
        // No folder: nothing to do.
        remove_domain_cookies_in(&root.join("missing"), "a.example")
            .await
            .unwrap();
        let _ = fs::remove_dir_all(&root).await;
    }
}
