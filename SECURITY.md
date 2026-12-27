# Security

Report vulnerabilities through GitHub private vulnerability reporting when available. Otherwise open a brief issue asking for a private contact channel. Do not publish tokens, exploit details, user data, or private media.

Include the affected commit or image, impact, and safe reproduction details. Coordinate disclosure with the maintainers.

The Bot production container runs as a non-root user with a read-only root filesystem, dropped capabilities, no-new-privileges, and bounded temporary storage. Do not use privileged mode or disable host security controls as a workaround.

The yt-dlp updater uses the same image digest as the Bot and receives only the
host `tools` directory as writable storage. It does not load `runtime.env` or
receive the Discord token. It accepts releases only from the official stable
or nightly repositories, requires HTTPS-only downloads, verifies the primary
upstream signing-key fingerprint and signature over SHA2-256SUMS, and checks
the hashes of both the CLI and Python zipapp. It switches the managed version
only after the Bot's canary command confirms that both backends can extract
and read media bytes. The Bot mounts managed tools read-only and falls back to
the image-pinned version if managed verification or Python worker startup
fails. The updater's public key is not a secret; do not replace it without
reviewing the new upstream fingerprint and release verification path.
