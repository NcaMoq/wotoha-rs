# Legacy native Linux migration

This page is retained for operators migrating an older native/systemd installation. It is not the supported setup for new hosts.

The supported Bot deployment is the digest-pinned Linux/amd64 Docker image. Follow [Docker production deployment](docker-deploy.md) for migration, persistent data, upgrade, and rollback steps.

Do not install or re-enable the former native Wotoha systemd service for a new production deployment. Keep the old installation and data intact until the Docker service has passed its startup check and operated normally through a restart.
