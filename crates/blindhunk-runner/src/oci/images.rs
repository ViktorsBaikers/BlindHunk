//! The pinned images and the paths of the tools the backend runs inside them. Digests are the
//! `RepoDigests` of the tags named here; an image is only ever referenced as `name@sha256:...`.

pub struct Image {
    pub reference: &'static str,
    pub env: &'static str,
    pub df: &'static str,
    pub tar: &'static str,
    pub sleep: &'static str,
}

pub const BUSYBOX: Image = Image {
    reference: "docker.io/library/busybox:1.37@sha256:5b0da975d434fb4475a57a353c505122dffbe8b066b7414a3a4391e20bc41028",
    env: "/usr/bin/env",
    df: "/bin/df",
    tar: "/bin/tar",
    sleep: "/bin/sleep",
};
pub const PYTHON: Image = Image {
    reference: "docker.io/library/python:3.13-slim@sha256:608ead88b4be5e5f73e861b3fc7cc07076c9565a907051140a252e4d7be36534",
    env: "/usr/bin/env",
    df: "/bin/df",
    tar: "/bin/tar",
    sleep: "/bin/sleep",
};
pub const NODE: Image = Image {
    reference: "docker.io/library/node:26-slim@sha256:a74d637856659a6f5bb7e8e815a0c9c0be1901711ae0d0279c1e8a53e8d0c27e",
    env: "/usr/bin/env",
    df: "/bin/df",
    tar: "/bin/tar",
    sleep: "/bin/sleep",
};

pub const ALL: [&Image; 3] = [&BUSYBOX, &PYTHON, &NODE];

/// The tool paths for `reference`; an image outside the table gets the busybox paths, which the
/// python and node images share.
pub fn tools(reference: &str) -> &'static Image {
    ALL.into_iter()
        .find(|image| image.reference == reference)
        .unwrap_or(&BUSYBOX)
}

/// True for `<name>[:<tag>]@sha256:<64 lowercase hex>` with a name that cannot be read as an option.
pub fn is_pinned(reference: &str) -> bool {
    let Some((name, digest)) = reference.split_once("@sha256:") else {
        return false;
    };
    let name_ok = name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._/:-".contains(&b));
    name_ok
        && digest.len() == 64
        && digest
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every reference is `docker.io/library/<name>:<tag>@sha256:<64 hex>`: never a bare tag.
    #[test]
    fn every_image_is_digest_pinned() {
        for image in ALL {
            assert!(
                is_pinned(image.reference),
                "{} is not pinned",
                image.reference
            );
            let name = image.reference.split_once('@').unwrap().0;
            assert!(
                name.starts_with("docker.io/library/") && !name.ends_with(":latest"),
                "{name}"
            );
            assert!(name.contains(':'), "{name} carries no tag");
            assert_eq!(tools(image.reference).reference, image.reference);
        }
        let digest = "0".repeat(64);
        for bad in [
            "busybox:latest".to_string(),
            "docker.io/library/busybox:1.37".to_string(),
            format!("busybox@sha256:{}", "0".repeat(63)),
            format!("busybox@sha256:{}", "G".repeat(64)),
            format!("busybox@sha256:{}", "A".repeat(64)),
            format!("-busybox@sha256:{digest}"),
            format!("a b@sha256:{digest}"),
            format!("busybox@sha512:{digest}"),
        ] {
            assert!(!is_pinned(&bad), "{bad}");
        }
        assert!(is_pinned(&format!("busybox:1.37@sha256:{digest}")));
    }
}
