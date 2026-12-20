# Cloud Drives

An Omarchy bar widget, Folio sidebar plugin, and Rust background service, built on [rclone](https://rclone.org), for streaming and two-way syncing your cloud drives:

<p align="center">
  <img src="docs/images/panel.png" alt="Cloud Drives panel" width="420" valign="top" />
  <img src="docs/images/add-drive.png" alt="Connect a cloud drive" width="420" valign="top" />
</p>

- **One folder per cloud in `~/Cloud`.** Every connected drive gets its own folder (e.g. `~/Cloud/GoogleDrive`, `~/Cloud/Fastmail`, `~/Cloud/Umbrel`) and each connection is set to either **Stream** or **Sync** mode in its connection settings.
  - **Stream:** mounted on demand via FUSE — files download when opened and live in the VFS cache, using almost no disk space.
  - **Sync:** kept as a real local folder on this device, synced both ways via `rclone bisync` with instant Linux `inotify` triggers, conflict preservation, and 30-day local backups.
  - **Folder filtering:** in each drive's connection settings, choose **Choose folders…** to include only specific cloud folders or exclude selected ones from stream/sync.
- **Folio sidebar integration (`folio-plugin/`):** automatically adds a **Cloud Drives** section in Omarchy's Folio file browser listing every enabled drive with its brand icon.
- **First-class providers:** Google Drive (with guided own OAuth client setup), **Fastmail Files (WebDAV)**, iCloud Drive, Microsoft OneDrive, Dropbox, **Umbrel (SSH / SFTP)**, Nextcloud / ownCloud, S3-compatible storage (AWS, MinIO, Cloudflare R2), Box, pCloud, Proton Drive, WebDAV, and any remote already configured in `rclone`.

## Architecture

- **Backend (`src/`):** Single compiled Rust binary (`cloud-drives`) providing the background daemon, CLI, and authenticated widget bridge. Zero Python runtime dependency; low memory footprint (~5 MB RSS) and fast local scanning/filtering.
- **UI (`ui/`):** Native Quickshell / QML Omarchy bar widget (`johnagan.cloud-drives`).

## Install

Requirements: Omarchy 4 (Quickshell), `rclone`, `fuse3`, and Rust (`cargo`) to build.

```bash
./install.sh --link    # build release binary, symlink into ~/.config/omarchy/plugins, enable widget
# or
./install.sh           # build release binary and copy into ~/.config/omarchy/plugins
```

To start the daemon at login even without the bar widget:

```bash
cloud-drives service install
```

## Fastmail (WebDAV)

Fastmail Files is built in as a first-class provider:

- In the widget: click **Add drive → Fastmail**, enter your Fastmail email and an app password with **Files (WebDAV)** access (button opens Fastmail's App Passwords page), choose **Stream** or **Sync**, and connect.
- From the CLI:

```bash
cloud-drives add-credentials Fastmail fastmail --mode stream <<'EOF'
{"user": "you@fastmail.com", "pass": "<app-password>"}
EOF
# or --mode sync to keep a local copy in ~/Cloud/Fastmail
```

This configures `rclone` with `type = webdav`, `vendor = fastmail`, and `url = https://myfiles.fastmail.com/` (supporting modification times and SHA1/MD5 hashes).

## Google Drive (Own OAuth Client)

rclone's shared Google OAuth client is throttled and retiring. Cloud Drives includes the guided setup for your own Google Cloud OAuth Desktop client (both in the widget and via `cloud-drives add-oauth Drive drive --own-client` or `cloud-drives set-client-id Drive`).

## Command line

```bash
cloud-drives status [--json]
cloud-drives mode Drive stream|sync
cloud-drives stream Drive on|off [--force]
cloud-drives stream-all on|off
cloud-drives keep Drive:Documents/Notes [~/Cloud/Drive/Notes]
cloud-drives unkeep Drive:Documents/Notes [--delete-local]
cloud-drives sync [FOLDER]
cloud-drives pause|resume FOLDER...
cloud-drives offline [on|off]
cloud-drives alias FOLDER "Team notes"
cloud-drives exclude [FOLDER] [--add P] [--remove P] [--global]
cloud-drives resolve FOLDER resync|force|dismiss
cloud-drives browse Drive:Documents
cloud-drives size Drive:Documents/Notes
cloud-drives add-oauth Work drive --own-client
cloud-drives add-credentials Fastmail fastmail < creds.json
cloud-drives set-client-id Drive
cloud-drives client-guide drive|dropbox|onedrive|box|pcloud
cloud-drives reconnect Drive
cloud-drives label Drive "Google Drive" ; cloud-drives set-path Drive ~/Cloud/Drive
cloud-drives config [KEY [VALUE]]
cloud-drives log [-n 200] [--daemon]
cloud-drives open [Drive]
cloud-drives daemon [--ensure] | cloud-drives stop | cloud-drives watch
cloud-drives service install|uninstall
```

## Security and privacy

- Credentials live exclusively in `~/.config/rclone/rclone.conf` (never written by Cloud Drives directly and never passed on command lines).
- Direct HTTPS calls outside `rclone` use `rustls` with redirects strictly disabled (`Policy::none()`) and no token/response logging:
  - Google Drive / Dropbox change-feed probes (`oauth2.googleapis.com`, `www.googleapis.com`, `api.dropboxapi.com`)
  - One-time OneDrive / pCloud lookup right after sign-in (`graph.microsoft.com`, `api.pcloud.com`, `eapi.pcloud.com`)
- Local IPC authenticates peer UID via Linux `SO_PEERCRED`, validates the runtime directory with `O_NOFOLLOW | O_DIRECTORY`, writes config/state atomically with `0600`, and escapes terminal/bidi control characters in CLI and log output.

## License & Attribution

MIT. Based on [Clouds Guacamole](https://github.com/chickymonkeys/clouds-guacamole) (© 2026 chickymonkeys, MIT) and [ODrive](https://github.com/TiniTinyTerminator/ODrive) (© 2026 TiniTinyTerminator, MIT), rewritten in Rust as Cloud Drives.
