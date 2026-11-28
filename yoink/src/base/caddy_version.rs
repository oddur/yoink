//! Caddy versions: the version in the output of `caddy version` and in
//! an image tag. Pure text functions, shared by config validation and
//! the proxy layer.

/// A Caddy version: major, minor, patch.
pub type CaddyVersion = (u32, u32, u32);

/// A version in a tag. The patch is `None` for a tag such as `2.6`.
pub type TagVersion = (u32, u32, Option<u32>);

/// The first Caddy version that loads a new config while its admin API
/// listens on a unix socket (caddyserver/caddy#5063). Each `/load`
/// starts a new admin listener on the same socket. Caddy 2.6.0 and
/// earlier on Linux bind the socket path again, and the bind fails with
/// "address already in use" (caddyserver/caddy#5056). Caddy 2.6.1 and
/// later use the open socket again, and remove an old socket file
/// before they bind.
pub const MIN_CADDY_VERSION: CaddyVersion = (2, 6, 1);

/// [`MIN_CADDY_VERSION`] as text.
pub const MIN_CADDY_VERSION_TEXT: &str = "2.6.1";

/// The version in the output of `caddy version`, for example
/// `v2.6.4 h1:…` or `v2.7.0-beta.1 h1:…`.
#[must_use]
pub fn parse_caddy_version(output: &str) -> Option<CaddyVersion> {
    let word = output.split_whitespace().next()?.strip_prefix('v')?;
    let mut parts = word.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = leading_number(parts.next()?)?;
    Some((major, minor, patch))
}

/// The version in `tag`, for example `2.6.0-alpine`, `2.6-builder` or
/// `v2.8.4`. `None` when the tag has no minor version, for example `2`
/// or `latest`.
#[must_use]
pub fn tag_version(tag: &str) -> Option<TagVersion> {
    let tag = tag.strip_prefix('v').unwrap_or(tag);
    let mut parts = tag.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = leading_number(parts.next()?)?;
    let patch = parts.next().and_then(leading_number);
    Some((major, minor, patch))
}

/// The version in the tag of `image`, for example `caddy:2.6.0-alpine`.
/// `None` when the image has no tag or the tag has no minor version.
#[must_use]
pub fn image_tag_version(image: &str) -> Option<TagVersion> {
    let image = image.split_once('@').map_or(image, |(name, _)| name);
    let (_, tag) = image.rsplit_once(':').filter(|(_, t)| !t.contains('/'))?;
    tag_version(tag)
}

/// True when the tag version `tag` can be older than
/// [`MIN_CADDY_VERSION`]. A tag without a patch version, for example
/// `2.6`, can be an image of `2.6.0`.
#[must_use]
pub fn tag_is_too_old((major, minor, patch): TagVersion) -> bool {
    (major, minor, patch.unwrap_or(0)) < MIN_CADDY_VERSION
}

/// The number at the start of `s`: `0` for `0-beta`.
fn leading_number(s: &str) -> Option<u32> {
    let end = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    s[..end].parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caddy_version_output_is_parsed() {
        assert_eq!(parse_caddy_version("v2.6.4 h1:abc=\n"), Some((2, 6, 4)));
        assert_eq!(parse_caddy_version("v2.7.0-beta.1 h1:x"), Some((2, 7, 0)));
        assert_eq!(parse_caddy_version("v2.10.2"), Some((2, 10, 2)));
        assert_eq!(parse_caddy_version("(devel)"), None);
        assert_eq!(parse_caddy_version(""), None);
    }

    #[test]
    fn image_tag_version_is_parsed() {
        assert_eq!(image_tag_version("caddy:2.6.0"), Some((2, 6, Some(0))));
        assert_eq!(image_tag_version("caddy:2.6"), Some((2, 6, None)));
        assert_eq!(
            image_tag_version("caddy:2.5.2-alpine"),
            Some((2, 5, Some(2)))
        );
        assert_eq!(image_tag_version("caddy:2.6-builder"), Some((2, 6, None)));
        assert_eq!(
            image_tag_version("registry:5000/me/caddy:2.7.6@sha256:ab"),
            Some((2, 7, Some(6)))
        );
        assert_eq!(image_tag_version("caddy:2"), None);
        assert_eq!(image_tag_version("caddy:latest"), None);
        assert_eq!(image_tag_version("registry:5000/caddy"), None);
        assert_eq!(image_tag_version("caddy"), None);
        assert_eq!(tag_version("v2.8.4"), Some((2, 8, Some(4))));
    }

    #[test]
    fn old_tags_are_too_old() {
        assert!(tag_is_too_old((2, 6, Some(0))));
        assert!(tag_is_too_old((2, 6, None)));
        assert!(tag_is_too_old((2, 5, Some(9))));
        assert!(!tag_is_too_old((2, 6, Some(1))));
        assert!(!tag_is_too_old((2, 7, None)));
    }
}
