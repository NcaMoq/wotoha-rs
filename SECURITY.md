# Security

Report vulnerabilities through GitHub private vulnerability reporting when available. Otherwise open a brief issue asking for a private contact channel. Do not publish tokens, exploit details, user data, or private media.

Include the affected commit or image, impact, and safe reproduction details. Coordinate disclosure with the maintainers.

The Bot production container runs as a non-root user with a read-only root filesystem, dropped capabilities, no-new-privileges, and bounded temporary storage. Do not use privileged mode or disable host security controls as a workaround.
