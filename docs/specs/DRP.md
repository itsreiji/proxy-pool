# Disaster recovery plan

Scope: recovering proxy-pool after loss or corruption of its machine, config, credentials or relay. There is no HA, replication or managed backup today: one operator, one host, one config file, plus the Worker deployment. This plan covers what can be done with what exists and marks decisions that are still open.

## Recovery objectives

RTO (time to restore service) and RPO (acceptable data loss) are open decisions, not promises:

| Objective | Decision |
| --- | --- |
| RTO | Open: depends on a spare host, the Worker account and the backup location |
| RPO | Open: the config is only as fresh as the last backup; traffic counters reset on restart |
| Backup retention | Open |
| Offsite backup location | Open |

Do not publish an RTO or RPO number until the operator chooses one. The procedures below only reduce the recovery work.

## Assets and where they live

| Asset | Location today | Recoverable without backup? |
| --- | --- | --- |
| Config (hashes, JWT secret, relay token) | `$XDG_CONFIG_HOME/proxy-pool/config.toml` or `~/.config/...`, 0600 | No: credentials and relay token are lost |
| Proxy and web plaintext passwords | Printed once by `init`; only hashes are stored | No, unless kept in a password manager |
| Worker source | Git repository | Yes: redeploy from git |
| Worker secrets | Cloudflare account | No: must be re-set; the token can be regenerated |
| Binary | Build from git or install | Yes |
| Traffic totals | Memory only | Not applicable: reset on restart |

## Failure scenarios

### Config corruption or accidental deletion

Impact: the daemon cannot start; hashes and relay credentials are gone.
Detection: `check` fails with a TOML or IO error; `run` exits 1.
Recovery: restore the newest backup to the same path, `chmod 600`, run `check`, start. If no backup exists, run `init --force` (new credentials), re-add relay settings, re-set the Worker secret if needed, and update every client.

### Lost credentials

Impact: clients cannot authenticate, and the operator cannot log in once the UI exists.
Detection: repeated 407s, or no record of the password.
Recovery: there is no reveal command, only hashes are stored. Reset with `init --force` (which also resets relay settings) or edit the hash, then update magpie and the web login. Store the new credentials in a password manager immediately.

### Worker compromise

Impact: someone can use the relay, inspect or redirect traffic, or burn quota.
Detection: unexpected deploys in the Cloudflare dashboard, unknown traffic, changed secrets.
Recovery: rotate `MAGPIE_RELAY_TOKEN` or the Basic pair, redeploy the Worker from the known-good git revision, review the dashboard history, update the config, restart. If the Cloudflare account itself is compromised, rotate the account API token and the account recovery methods first.

### Worker deletion

Impact: every CONNECT through the relay fails with 502 (or 504 on timeout).
Detection: relay handshake errors; the Worker URL returns 404 or a Cloudflare error page.
Recovery: `npx wrangler deploy` from `workers/cloudflare-tunnel`, re-set the secrets. The URL stays the same if the Worker name is unchanged; otherwise update `[relay] url`.

### Relay outage (Cloudflare down, quota exhausted)

Impact: CONNECTs fail or time out.
Detection: 502 and 504 spikes; debug logs show relay errors.
Recovery: disable the relay in the config (a deliberate operator action) or wait. With `relay.enabled = true` there is no automatic fallback to direct; fail-closed pool behavior is Planned (M3). Confirm `relay: disabled` in `check` output after the change.

### Disk loss or host loss

Impact: config, binary and logs are gone.
Detection: host unreachable.
Recovery: follow the fresh-machine procedure below.

### Bad upgrade

Impact: the binary does not start, or the config schema is newer than the binary understands.
Detection: `check` fails after the upgrade; `UnsupportedSchema` names the found and expected versions.
Recovery: restore the previous binary and the matching config backup, run `check`, start. Keep both until the new version has run cleanly.

## Backup strategy

- Config: after every change, copy it with 0600 preserved, encrypt at rest (for example with age or gpg), and keep it off the machine. A plaintext copy on a shared disk is a credential leak.
- Credentials: store the plaintext proxy and web passwords in a password manager at `init` time; they cannot be recovered from hashes.
- Worker: the source is in git; secrets live in the Cloudflare account and should also be recorded in the password manager.
- Binary: keep the last known-good build; packaged releases are Planned (M7).
- Test a restore, do not just take backups.

## Recovery on a fresh machine

- [ ] Install Rust 1.85+ or the packaged binary, and Node 22 if the Worker must be redeployed.
- [ ] Restore the config to `$XDG_CONFIG_HOME/proxy-pool/config.toml` (or `~/.config/proxy-pool/config.toml`) with 0600 and a 0700 directory.
- [ ] Run `proxy-pool check --config <path>`.
- [ ] If the relay is enabled, confirm the Worker exists and the secret matches; otherwise CONNECT fails with 502.
- [ ] Start `proxy-pool run`.
- [ ] Point magpie at `http://127.0.0.1:3333` with the proxy credentials.
- [ ] Send one HTTPS request and confirm the CONNECT and tunnel-close lines in debug logs.

## Rollback

- Binary: keep the previous `proxy-pool` binary until the new one is verified; restore it if startup or traffic fails.
- Config schema: keep a copy of the config from before the upgrade. An older binary rejects a newer schema, so binary and config roll back together.
- Worker: redeploy the previous git revision with wrangler. Secrets are not part of the script and survive a redeploy unless changed.

## Post-incident review

- [ ] Timeline: first symptom, detection, actions, recovery.
- [ ] Impact: which clients and targets failed, for how long, and whether traffic was exposed.
- [ ] Root cause, with evidence from logs and dashboards.
- [ ] What was rotated (Worker secret, relay token, proxy and web credentials, JWT secret) and where the new values are stored.
- [ ] Backup or procedure gaps found, and the fix with an owner.
- [ ] RTO and RPO observations that inform the still-open decision.
- [ ] Update this document and the runbook if a step was wrong or missing.
