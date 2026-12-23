//! Which repository URLs a project may have (spec 02, "Project Aggregate").
//!
//! The URL is shown to every reader of the project and is meant to be handed to
//! Git later, so it must neither carry a credential nor be anything Git would
//! treat as an option, a local path or a remote helper (`ext::`).

use crate::{Error, Result};
use std::net::Ipv6Addr;

/// Check that `url` is an `https`, `http`, `ssh` or `git` URL with a host and a
/// path, or scp-like (`user@host:path`), and carries no credential.
///
/// # Errors
///
/// [`crate::Error::Validation`] otherwise. The message never repeats any part
/// of the URL, which may contain a credential.
pub fn validate_repository_url(url: &str) -> Result<()> {
    if url.trim().is_empty() {
        return invalid("Repository URL cannot be empty");
    }
    if url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return invalid("Repository URL cannot contain whitespace or control characters");
    }
    // Git decodes these, and an encoded newline can then forge a line of the
    // credential helper protocol.
    if has_encoded_control(url) {
        return invalid("Repository URL cannot contain encoded control characters");
    }
    if url.starts_with('-') {
        return invalid("Repository URL cannot start with '-'");
    }
    // Neither is needed to name a repository, and a query is a common place
    // for an access token.
    if url.contains(['?', '#']) {
        return invalid("Repository URL cannot have a query or a fragment");
    }

    match url.split_once("://") {
        Some((scheme, rest)) => validate_with_scheme(scheme, rest),
        None => validate_scp_like(url),
    }
}

fn validate_with_scheme(scheme: &str, rest: &str) -> Result<()> {
    let is_ssh = scheme.eq_ignore_ascii_case("ssh");
    if !is_ssh
        && !["https", "http", "git"]
            .iter()
            .any(|allowed| scheme.eq_ignore_ascii_case(allowed))
    {
        return invalid("Repository URL must use https, http, ssh or git, or be user@host:path");
    }

    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let host_and_port = match authority.rsplit_once('@') {
        Some((user, host_and_port)) if is_ssh => {
            validate_user(user)?;
            host_and_port
        }
        // A lone user name may be a token, as in `https://<token>@host/`.
        Some(_) => {
            return invalid(
                "Repository URL cannot contain a user name, password or token; \
                 only ssh URLs may name a user",
            )
        }
        None => authority,
    };

    let port = strip_host(host_and_port)?;
    let port_is_valid = port.is_empty()
        || port.strip_prefix(':').is_some_and(|digits| {
            digits.bytes().all(|b| b.is_ascii_digit())
                && digits.parse::<u16>().is_ok_and(|port| port != 0)
        });
    if !port_is_valid {
        return invalid("Repository URL has an invalid port");
    }
    validate_path(path)
}

fn validate_scp_like(url: &str) -> Result<()> {
    let Some((user, rest)) = url.split_once('@') else {
        return invalid("Repository URL must use https, http, ssh or git, or be user@host:path");
    };
    validate_user(user)?;
    let Some(path) = strip_host(rest)?.strip_prefix(':') else {
        return invalid("Repository URL must have a path");
    };
    if path.starts_with('-') {
        return invalid("The path of a repository URL cannot start with '-'");
    }
    validate_path(path)
}

fn validate_user(user: &str) -> Result<()> {
    if user.contains(':') {
        return invalid("Repository URL cannot contain a password or token");
    }
    // `%` is left out: it could hide a ':' and so a password.
    let is_valid = user.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
        && user
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-+".contains(&b));
    if !is_valid {
        return invalid("Repository URL has an invalid user name");
    }
    Ok(())
}

/// Check the host that `text` starts with, and return what follows it.
fn strip_host(text: &str) -> Result<&str> {
    let (is_valid, rest) = if let Some(bracketed) = text.strip_prefix('[') {
        let (address, rest) = bracketed.split_once(']').unwrap_or(("", ""));
        (address.parse::<Ipv6Addr>().is_ok(), rest)
    } else {
        let (host, rest) = text.split_at(text.find(':').unwrap_or(text.len()));
        // Starting with a letter or digit also keeps SSH from reading the host
        // as an option.
        let is_valid = host.starts_with(|c: char| c.is_ascii_alphanumeric())
            && host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
        (is_valid, rest)
    };
    if !is_valid {
        return invalid("Repository URL has a missing or invalid host");
    }
    Ok(rest)
}

fn validate_path(path: &str) -> Result<()> {
    if path.trim_matches('/').is_empty() {
        return invalid("Repository URL must have a path");
    }
    Ok(())
}

/// Whether `url` contains `%00` to `%1F` or `%7F`.
fn has_encoded_control(url: &str) -> bool {
    url.as_bytes().windows(3).any(|w| {
        w[0] == b'%'
            && ((matches!(w[1], b'0' | b'1') && w[2].is_ascii_hexdigit())
                || (w[1] == b'7' && w[2].eq_ignore_ascii_case(&b'f')))
    })
}

fn invalid<T>(message: &str) -> Result<T> {
    Err(Error::validation(message))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    #[rstest]
    #[case("https://github.com/user/repo.git")]
    #[case("HTTPS://github.com/user/repo")]
    #[case("http://localhost:3000/repo")]
    #[case("https://example.com/@scope/repo")]
    #[case("ssh://git@github.com/user/repo.git")]
    #[case("ssh://git@github.com:2222/~user/repo.git")]
    #[case("ssh://host/repo")]
    #[case("git://example.com/repo.git")]
    #[case("https://[::1]:8443/repo.git")]
    #[case("git@github.com:user/repo.git")]
    #[case("deploy-bot@my_host:/srv/git/repo.git")]
    #[case("git@[2001:db8::1]:repo.git")]
    #[case("https://example.com/my%20repo%C3%A9%7E")]
    fn accepts(#[case] url: &str) {
        validate_repository_url(url).unwrap();
    }

    #[rstest]
    #[case::empty("")]
    #[case::blank("  ")]
    #[case::inner_space("https://example.com/my repo")]
    #[case::surrounding_space(" https://example.com/repo")]
    #[case::newline("https://example.com/repo\n")]
    #[case::nul("https://example.com/re\0po")]
    #[case::encoded_newline("https://example.com/repo%0ahost=evil")]
    #[case::encoded_nul("ssh://git@example.com/repo%00")]
    #[case::encoded_delete("https://example.com/repo%7f")]
    #[case::option("--upload-pack=touch@host:x")]
    #[case::file("file:///srv/repo.git")]
    #[case::ftp("ftp://example.com/repo")]
    #[case::remote_helper("ext::sh")]
    #[case::remote_helper_with_url("ext::https://example.com/repo")]
    #[case::absolute_path("/srv/repo.git")]
    #[case::relative_path("../repo@host:x")]
    #[case::windows_path("C:\\repo")]
    #[case::scp_without_user("github.com:user/repo.git")]
    #[case::no_scheme("github.com/user/repo")]
    #[case::no_host("https:///repo")]
    #[case::port_only("https://:80/repo")]
    #[case::no_path("https://repo.git")]
    #[case::root_path("https://example.com//")]
    #[case::scp_no_path("git@github.com:")]
    #[case::scp_no_colon("git@github.com")]
    #[case::scp_no_host("git@:repo")]
    #[case::scp_option_path("git@github.com:-x")]
    #[case::option_host("ssh://-oProxyCommand=x/repo")]
    #[case::option_host_after_user("ssh://git@-oProxyCommand/repo")]
    #[case::option_user("ssh://-oProxyCommand@host/repo")]
    #[case::encoded_option_host("ssh://%2DoProxyCommand/repo")]
    #[case::scp_option_host("git@-oProxyCommand:repo")]
    #[case::bad_port("https://example.com:port/repo")]
    #[case::zero_port("https://example.com:0/repo")]
    #[case::large_port("https://example.com:65536/repo")]
    #[case::signed_port("https://example.com:+80/repo")]
    #[case::bad_ipv6("https://[::zz]/repo")]
    #[case::open_ipv6("https://[::1/repo")]
    #[case::after_ipv6("https://[::1]x/repo")]
    #[case::backslash_host("https://example.com\\@evil/repo")]
    fn rejects(#[case] url: &str) {
        let result = validate_repository_url(url);
        assert!(matches!(result, Err(Error::Validation(_))), "{result:?}");
    }

    #[rstest]
    #[case::password("https://user:s3cret@example.com/repo")]
    #[case::token_as_user("https://s3cret@example.com/repo")]
    #[case::token_as_password("https://:s3cret@example.com/repo")]
    #[case::at_in_password("https://user:p@s3cret@example.com/repo")]
    #[case::slash_in_password("https://user:s3cret/x@example.com/repo")]
    #[case::ssh_password("ssh://git:s3cret@example.com/repo")]
    #[case::encoded_ssh_password("ssh://git%3As3cret@example.com/repo")]
    #[case::git_password("git://user:s3cret@example.com/repo")]
    #[case::encoded_userinfo("https://user%3As3cret%40example.com/repo")]
    #[case::scp_password("git:s3cret@example.com:repo")]
    #[case::query("https://example.com/repo?access_token=s3cret")]
    #[case::fragment("https://example.com/repo#s3cret")]
    #[case::other_scheme("ftp://user:s3cret@example.com/repo")]
    #[case::with_space("https://user:s3cret@example.com/my repo")]
    fn rejects_a_credential_without_repeating_it(#[case] url: &str) {
        let error = validate_repository_url(url).unwrap_err();

        assert!(matches!(error, Error::Validation(_)));
        assert!(!format!("{error} {error:?}").contains("s3cret"), "{error}");
    }
}
