# VPS operation

The Music service is independent of TTS and Helper. Its Rust binary contains both the Discord runtime and the dashboard assets. The canonical source build is `docker build -t vozen-music:<revision> .`. Verify the source revision, tests, image identity and `--check` before starting it.

Production directory: `/srv/vozen-secure/music`, on the existing encrypted Vozen filesystem. Keep `.env` private to root (0600); set `DISCORD_TOKEN`, `DISCORD_APPLICATION_ID`, `DISCORD_CLIENT_SECRET`, `MUSIC_DASHBOARD_ORIGIN=https://api.vozen.org`, and the validated `MUSIC_IMAGE` tag. Register `https://api.vozen.org/music/auth/callback` in the dedicated Music application's Discord OAuth2 redirects. Do not reuse other bots' credentials.

Copy `compose.production.yaml` into this directory and create `data` with ownership `10001:10001`, mode 0700. Import any existing `skip-settings.json` only after stopping its previous writer. Do not run both local and VPS gateways for this application.

The production Compose file clears `DISCORD_GUILD_ID`, enabling global commands and all installed servers. Previously registered development guild commands may still override their matching global commands in that original guild. Both use the same handlers. The HTTP port is published only at `127.0.0.1:8790`. Keep it behind HTTPS.

Install `vozen-music.service` in `/etc/systemd/system`, reload systemd, and enable/start that service. Systemd owns restarts; container automatic restart is deliberately disabled so the service waits for the encrypted mount. The service is also wanted by Docker, allowing dependency restart ordering. Do not enable the development Compose project on the VPS.

The existing Caddy configuration uses its persisted JSON API configuration and `--resume`; its historical Caddyfile is not authoritative. Add a path-specific reverse proxy for `/music` and `/music/*` under the existing `api.vozen.org` host, preserving all other routes and TLS settings. Give this route `@id: vozen_music`, forward to `127.0.0.1:8790`, and use Caddy's Etag/If-Match protection when inserting it. Keep a private copy of the preceding config. Rollback removes only that route through `/id/vozen_music`; do not restore a whole old config over concurrent changes.

Acceptance: exact active image, `vozen-music.service` active, Discord gateway connected, `/music/health` returns 200 over HTTPS with `status` `ok`, unauthenticated settings return 401, OAuth redirect and secure cookies match the configured origin, and existing TTS/Helper health remains healthy. Test a real Discord login, a manager settings read/save, and persisted settings after a Music-only restart. Reboots and long-running voice playback require separate evidence.

`/music/health` always answers 200. Its `status` is `degraded` while Discord is disconnected (`gateway` is `false`) or while the session map has been locked for 60 seconds (`sessions_stuck` is `true`). After 120 seconds Music exits, systemd starts it again and the saved playbacks resume. Failed commands and buttons leave one log line with the server id, at most once a minute for the same error in the same server.

Rollback: stop `vozen-music.service` before restarting the previously validated local Music container. Preserve the VPS `data` directory; copy newer settings back before resuming local use. The initial remote service has no previous production release. For later upgrades, retain the previous image and configuration and restore `MUSIC_IMAGE` before restarting the service. JSON settings currently have no migration. Saved playbacks resume after a restart. Web sessions do not, so dashboard users must sign in again.

This installation does not add Music to existing cloud backup jobs. Those jobs' existing scope is unchanged. Preserve a consistent private copy of the settings and credentials when extending the backup plan.

## Data retention

When Music leaves a server (removed, kicked or the server deleted), it records the time in the `departures` table. A Discord outage is not a leave. Servers that removed Music while it was offline are recorded when it next connects, by comparing stored servers with the gateway's server list. If Music rejoins, the record is dropped and nothing is deleted.

An hourly job, first run right after connecting, deletes every server recorded 30 days earlier or more. It deletes the server's rows in `settings`, `ratings`, `privacy`, `track_listening`, `playback`, `station_usage`, `command_server_last` and `command_journey`, removes the server from the imported `skip-settings.json`, and empties the SQLite write-ahead log. `secure_delete` is on, so deleted rows are overwritten. A server that Music's cache still lists is skipped and stays scheduled; a new leave event resets its time. Deletion runs only while Music is running; after downtime it happens on the next start. Backups, if added later, need their own retention.

The same job trims the command counts of every server: `command_daily` (totals per day, without a server) after 400 days and `command_server_last` (the last day a server used a command) after 30 days. `command_tracker` holds the day on which counting started and `command_list` the registered commands; neither holds server data.

## Plan access candidate

Music reads the existing central resolver using signed, guild-scoped requests. Set both `MUSIC_ENTITLEMENT_URL` and `MUSIC_ENTITLEMENT_SECRET` to enable the gates. With neither configured, the current access rules apply. The bot does not process payments, provision seats, or read the billing database. While the resolver does not answer, people can still start ordinary stations and those changes do not count towards the daily limit. My Station, skip and volume need a confirmed plan.

An active Plus member in a Music voice channel raises that call's target audio bitrate from 64 to 128 kbps, capped by the voice channel, and qualifies its starts for priority. Music rechecks membership and periodically refreshes access during playback. Server Premium qualifies independently of membership.

Set `MUSIC_TOPGG_TOKEN` in the protected environment after the Music project is listed on Top.gg. With entitlements and this project token enabled, Free managers need a current Top.gg vote to change the radio mode to 24/7. Auto-join needs Premium on the server and never uses the vote. Plus and Premium skip the Top.gg lookup. Returning to Session and server skip votes do not use this integration. Clearing the token disables only the Top.gg gate.

The production resolver listens on host loopback, outside the Music container. The optional socket and Compose override in this directory provide a private path. Validate the systemd proxy executable and the central listener, then:

1. Install `vozen-music-entitlement.socket` and `vozen-music-entitlement.service` in `/etc/systemd/system`, reload systemd, and enable and start the socket. The socket does not depend on the resolver: sockets start before `basic.target` and the resolver after it, so that ordering would be a boot cycle. The proxy service waits for the resolver on the first connection, and a resolver restart leaves the socket and the container's mount in place.
2. Copy `compose.entitlements.yaml` next to `compose.production.yaml`, and install `vozen-music.service.d/50-plans.conf` as `/etc/systemd/system/vozen-music.service.d/50-plans.conf`. It makes Music require the socket and adds the override to the systemd Compose commands.
3. Set `MUSIC_ENTITLEMENT_SOCKET=/run/vozen-music-entitlement/resolve.sock`, `MUSIC_ENTITLEMENT_URL=http://localhost/internal/v1/entitlements/resolve` and `MUSIC_ENTITLEMENT_SECRET` in the protected environment. Provision the signing secret through the existing host secret mechanism and never print it. Releases rewrite only the `MUSIC_IMAGE` line, so these lines survive releases and rollbacks.
4. Reload systemd and restart `vozen-music.service`.

`scripts/release-expansion.py` expects the socket mount exactly when the drop-in is installed, so later releases keep working with plans on. Keep the resolver on loopback and the socket out of the public proxy.

To turn plans off, remove the three variables and the drop-in, reload systemd, and restart Music. The socket can stay; nothing else connects to it.

Validate the candidate in an isolated Music application before enabling it for existing guilds. Exercise an unlicensed server with a Free member and a Plus member, and a Premium server with the same Free member. Verify quota across restart and midnight UTC, Discord buttons and slash commands, settings writes, queue priority, and actual voice output. Compare audio at 64 and 128 kbps, allowing for the channel bitrate cap. Removing the entitlement environment variables restores the original access policy. Keep the database in place when rolling back. The new counter table does not overwrite existing settings.
