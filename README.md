# webhookr

**Website and docs: https://kodin00.github.io/webhookr/**

A self-hosted webhook runner. Point a GitHub (or generic) webhook at it, and
when a webhook fires, webhookr does a `git pull` on the configured branch and
runs your deploy command — logging everything so you can tail it later.

Projects can be cloned automatically from a repository URL (or auto-detected
from an existing checkout), deployed with built-in Docker Compose presets, and
exposed on your own HTTPS domain through a Cloudflare Tunnel or your own reverse
proxy. Manage it from a terminal UI, a CLI, or an optional browser dashboard.

On a fresh server one command installs it and opens a setup wizard for OS
updates, Docker, the tunnel, the dashboard and an optional image registry.

Every deploy records the commit it shipped, so a bad one can be undone:
rollback redeploys any past successful run — restoring the database dump from
just before it, when the project has a database.

## Install

```sh
curl -fsSL https://github.com/kodin00/webhookr/releases/latest/download/install.sh | sh
```

Installs the Linux binary (x86_64 or ARM64) to `/usr/local/bin/webhookr`,
verifies its checksum, and sets up a `webhookr` systemd service that starts on
boot and restarts on failure. The first time, it then opens [server
setup](#server-setup). The script itself never changes your OS packages.

| Variable | Effect |
| --- | --- |
| `WEBHOOKR_NO_INIT=1` | Do not open setup after a first install |
| `WEBHOOKR_USER=<name>` | Account the service runs as (default: the current one on an update, else whoever runs the command) |
| `WEBHOOKR_INSTALL_DIR=<dir>` | Where the binary goes |

With `curl ... | sh`, put these on the `sh` side: `curl ... | WEBHOOKR_NO_INIT=1 sh`.

### Updating

From the app: **Settings → Version → Update and restart** in the web UI, or
`Update webhookr` (`v`) in the TUI. From a shell:

```sh
webhookr version       # what is running, and what is published
webhookr update        # replace this binary with the published build
```

Re-running the install one-liner also works — it replaces the binary, rewrites
the systemd unit, and restarts the service, keeping the account it runs as. On a
server that is already configured it does not open setup.
`releases/latest/download` serves whatever `latest` points at
right now, so if you push and install within a couple of minutes you can
silently reinstall the old build — `webhookr version` is the check.

Self-update needs write access to the installed binary. The daemon does not
run as root, so a root-owned binary must be updated via the install one-liner
(which uses `sudo`). Updating from the web UI or `serve` exits the process on
purpose so the service manager starts the new binary — under systemd it comes
back; in a terminal it does not.

```sh
$ webhookr version
running:   0.2.1 (73deef9)
published: 0.2.1 (73deef9) (up to date)
```

`(local build)` instead of a commit means the binary was built from a checkout
rather than installed from a release.

## Server setup

On a fresh Debian (12+) or Ubuntu (22.04+) server, the install command opens a
setup wizard. You can start it yourself at any time; it is safe to run again:

```sh
webhookr init              # asks: browser or terminal
webhookr init --web        # browser setup (--port to change its port, 29992)
webhookr init --tui        # terminal setup
webhookr init --dry-run    # go through it, then print the plan and change nothing
```

**Browser setup** only listens on the server itself, so it prints an `ssh -L`
command to run on your own computer and a one-time code to enter. Press `Enter`
in the terminal for a new code. Both wizards do the same things, and every part
can be skipped:

1. Install OS updates, Docker, and automatic security updates (with an optional
   daily reboot time for updates that need one).
2. Connect a Cloudflare Tunnel, so the server is reachable without opening
   ports.
3. Publish an address for webhooks, such as `hooks.example.com`.
4. Turn on the [admin UI](#web-admin-ui) with a password, optionally on its own
   subdomain.
5. Install an [image registry](#image-registry).

If the server has no projects yet, publishing the webhook address also makes the
webhook port local-only. A server that already has projects keeps its listen
address. Nothing here installs a reverse proxy: ports 80 and 443 stay free for
your own projects.

On another Linux distribution, install Docker yourself; the wizard then offers
the Cloudflare, admin UI and registry steps.

### Cloudflare token

Create a custom token under [My Profile → API
Tokens](https://dash.cloudflare.com/profile/api-tokens), limited to the domain
you want to use, with:

| Permission | Used for |
| --- | --- |
| Account → Cloudflare Tunnel → Edit | The tunnel and its routes |
| Zone → DNS → Edit | The subdomains |
| Zone → Zone → Read | Finding your domain |

It is stored encrypted. The key is on the same server, so this protects a copied
or backed-up config directory, not a server someone has already broken into. The
tunnel connector runs as the `webhookr-cloudflared` container and needs outbound
port 7844 (TCP and UDP).

```sh
webhookr cloudflare connect      # connect, change the token, or repair
webhookr cloudflare status
webhookr cloudflare update       # update cloudflared; nothing does this by itself
webhookr cloudflare disconnect   # remove the tunnel, its DNS records and the token here
```

`disconnect` does not revoke the token; delete it in the Cloudflare dashboard.

### Subdomains

Give any app on the server a subdomain through the tunnel, from the **Domains**
page in the web UI, `t` in the TUI, or the CLI:

```sh
webhookr route add app.example.com 3000                        # a local port
webhookr route add api.example.com http://localhost:8080 --project api
webhookr route list
webhookr route remove app.example.com
```

- Tunnel rules and DNS records that webhookr did not create are left alone. If a
  name is already in use, adding it is refused unless you pass `--force`.
- Cloudflare's free certificate covers one level (`app.example.com`, not
  `a.b.example.com`).
- Cloudflare limits uploads through its proxy (100 MB on the free plan).
- A route to the admin UI is refused until it has a password.
- Before going back to webhookr 0.6 or older, remove the admin UI's route: those
  versions have no login.
- Changing the webhook or admin port later does not update existing routes; add
  the route again.

### Dynamic DNS

Tunnel subdomains keep working when the server's IP address changes. For a name
that has to point straight at the server, such as the registry, `webhookr serve`
checks the public IPv4 address every minute and updates the record:

```sh
webhookr cloudflare ddns add direct.example.com
webhookr cloudflare ddns list
webhookr cloudflare ddns remove direct.example.com
```

A name like this shows the server's real IP address to anyone who looks it up.

## Image registry

An optional [Zot](https://zotregistry.dev) registry for your images, with its
own Let's Encrypt certificate. Install it from [server setup](#server-setup), or
with Cloudflare already connected:

```sh
webhookr registry install --hostname registry.example.com
docker login registry.example.com:5443 -u ci
```

The install prints the push username and password once; `webhookr registry
rotate` replaces the password.

- Open the registry's TCP port (5443, or `--port`) in your provider's firewall.
  It is not behind Cloudflare's proxy, which would limit the size of uploads.
- Its DNS record follows the server's IP address. Pass `--static-ip` if yours
  never changes.
- Installing accepts the Let's Encrypt terms of service.
- Certificates renew by themselves while `webhookr serve` runs. No port 80 is
  needed.
- `webhookr registry status --check` shows its state and tries the public
  address. `webhookr registry uninstall` removes it and keeps the images unless
  you add `--purge`.

### Deploy when an image is pushed

```sh
webhookr registry trigger add --id my-app team/app:main   # one tag
webhookr registry trigger add --id my-app team/app        # any tag
```

- Such a deploy uses the project's primary branch settings and does not pull the
  repository or back up the database.
- The **Compose pull** and **Compose up** presets run the pushed image;
  **Compose build** rebuilds from source instead.
- A push while webhookr is stopped, or of an identical image, does not deploy.
- Names without a digit (`latest`, `main`) are always kept. Of other tags, each
  repository keeps the 30 newest and the 10 pulled most recently.

The project's **Workflow** page in the web UI has a ready-made GitHub Actions
workflow that builds the image, pushes it and deploys. It lists the repository
secrets to add. If you deploy this way, remove the project's GitHub push webhook,
or every push deploys twice.

## How it works

- Each project maps a URL slug (`/hooks/<id>`) to a Git checkout plus a
  deployment preset or custom shell command.
- Incoming webhooks are authenticated against a per-project secret, then
  `git fetch` / `checkout` / `pull` runs before the command.
- Projects and the listen address live in one JSON config file, shared between
  the daemon and the management CLI/TUI.
- Run history and per-run logs are written to a separate state directory. Logs
  stream to disk as commands produce them, so a long `docker compose build` can
  be followed while it runs.
- Each run records what triggered it — `push by <user>`, `merge by <user>`,
  `workflow_dispatch by <user>`, `webhook`, `web UI`, or `cli` — shown on run
  pages, dashboard cards, and in Telegram messages.
- Any past successful run can be rolled back: the recorded commit is checked
  out detached and the preset re-run. Forward deploys dump the project's
  database (when one is configured) before touching git, so a rollback
  restores data as well as code.
- Only one run per project at a time; a trigger arriving while that project is
  already deploying is refused rather than queued, so two pushes cannot race
  `git pull` on the same checkout.

## Prerequisites

- Rust (via [mise](https://mise.jdx.dev/)) — `.mise.toml` pins the toolchain.
- Git, plus Docker with the Compose plugin for Compose presets.

## Build

```sh
mise exec -- cargo build --release
```

The binary is `target/release/webhookr`.

## Quick start

```sh
# 1. Register a project (auto-detects git remote, branch, and compose file from --path)
webhookr add \
  --name "My Site" \
  --path /srv/my-site \
  --repository https://github.com/me/my-site.git \
  --branch main \
  --preset compose_build \
  --compose-file compose.production.yaml

# 2. Get the deploy key / webhook secret + URL (printed on add, or via:)
webhookr key my-site

# 3. Optional: set your public domain (used in webhook URLs)
webhookr domain set hooks.example.com

# 4. Start the daemon (systemd recommended for production)
webhookr serve
# ...or launch the interactive TUI
webhookr
```

`webhookr add` prints the generated deploy key once; use `webhookr key <id>`
(aliases: `deploy-key`, `secret`) to show it again along with the webhook URL
and setup snippet, and `--rotate` to roll it.

## CLI reference

Run `webhookr --help` for the same list.

| Command | Description |
| --- | --- |
| `webhookr` | Launch the interactive TUI (blocks until you quit). |
| `webhookr serve [-p, --port <PORT>] [--web] [--no-web] [--web-port <PORT>]` | Run the daemon in the foreground; `--port` overrides the configured port. `--web` starts the admin UI for this run only. |
| `webhookr web enable [--port <PORT>] [--addr <ADDR>] [--hostname <HOST>]` | Turn the browser admin UI on (persisted). |
| `webhookr web port <PORT\|HOST:PORT>` | Set the browser admin UI port or listen address. |
| `webhookr init [--web\|--tui] [--port <PORT>] [--dry-run]` | Set up this server; see [Server setup](#server-setup). |
| `webhookr cloudflare connect\|status\|update\|disconnect` | Manage the Cloudflare Tunnel; `cloudflare ddns list\|add\|remove` manages [dynamic DNS](#dynamic-dns). |
| `webhookr route list\|add\|remove` | Manage which [subdomain](#subdomains) reaches which app. |
| `webhookr registry install\|status\|rotate\|uninstall` | Manage the [image registry](#image-registry); `registry trigger list\|add\|remove` sets which images deploy a project. |
| `webhookr web password [--clear]` | Set the admin UI password (hidden prompt, or stdin), or remove it. |
| `webhookr web disable` / `webhookr web status` | Turn it off / show its status, listen address, and URLs. |
| `webhookr domain` | Show the configured public domain. |
| `webhookr domain set <DOMAIN>` / `webhookr domain clear` | Set or clear the public domain (e.g. `hooks.example.com`) used for webhook URLs (`https://<domain>/hooks/<id>`). |
| `webhookr status` | Show the listen address, web UI status/port, public domain, whether the daemon is up, and every project with its webhook URL and last-run status. |
| `webhookr list` | Table of configured projects, deployment presets, and last-run state. |
| `webhookr show <ID>` | Inspect a project's config, webhook URL, working directory, command preview, and recent runs (alias: `info`). |
| `webhookr add [...]` | Add a project from a local checkout or repository URL (auto-detects `origin` remote, current branch, and compose file; supports `--workdir <DIR>`). |
| `webhookr edit <ID> [...]` | Update source, deployment preset, `--workdir <DIR>`, Compose file/profiles, or webhook settings (`--id <ID>` also supported). |
| `webhookr remove <ID> [--yes]` | Remove a project (prompts unless `--yes`; `--id <ID>` also supported). |
| `webhookr key <ID> [--rotate]` | Show the project's webhook URL, deploy key/secret, and setup snippet; `--rotate` generates a new one (aliases: `deploy-key`, `secret`; `--id <ID>` also supported). |
| `webhookr logs <ID> [--lines <N>]` | Tail the latest run's log (default 50 lines; `--id <ID>` also supported). |
| `webhookr run <ID> [--no-pull] [--branch <BRANCH>]` | Pull the latest source, then run the deployment; `--no-pull` deploys the checkout as-is (`--id <ID>` also supported). |
| `webhookr rollback <ID> [--to <RUN-OR-SHA>] [--no-db] [--yes]` | Roll a project back to a past successful run — the most recent, or the run id / commit sha `--to` names. `--no-db` skips the database restore; prompts unless `--yes`. |
| `webhookr backup <ID>` | Dump the project's database right now, outside any deploy run — the same dump a pre-deploy backup takes. |
| `webhookr clear-cache [--all] [--build-cache-only\|--docker-only\|--logs-only] [--dry-run]` | Free VPS disk space by pruning Docker build cache, stopped containers, unused images/networks, and old run logs (aliases: `prune`, `clean`). Never touches running containers or Docker volumes. |
| `webhookr github-key list\|add\|remove\|test` | Manage shared GitHub personal access tokens from the CLI (alias: `gh-key`). |
| `webhookr secrets list\|set\|get\|unset\|import\|source --id <ID> [...]` | Manage the project's deploy secrets and their Infisical source; see [Deploy secrets](#deploy-secrets). |
| `webhookr infisical list\|add\|remove\|test` | Manage Infisical connections (Machine Identities); see [Deploy secrets](#deploy-secrets). |
| `webhookr version [--offline]` | Show the running build and compare it with the published one. |
| `webhookr update [--check]` | Replace this binary with the published build; `--check` only reports. |

Branch management is covered under [Deploying several
branches](#deploying-several-branches-from-one-repository), and deploy
secrets under [Deploy secrets](#deploy-secrets).

## Deployment presets

| Preset | Behavior |
| --- | --- |
| `compose_build` | `docker compose -f <file> up -d --build --remove-orphans` |
| `compose_pull` | Pull images, then run Compose detached with orphan cleanup. |
| `compose_up` | Run Compose detached without forcing a pull or rebuild. |
| `custom` | Run the configured shell command from the project directory (or configured working directory). |
| --- | --- |

Use `--compose-profile <name>` more than once to enable Compose profiles.
Compose files must be relative to the checkout and cannot use `..` to escape it.

### Working directory

Set `--workdir <dir>` (alias `--working-dir`) when a project's deploy command
or Docker Compose setup lives in a subdirectory (e.g. `apps/api` or `deploy`)
or another path, instead of wrapping commands in `cd subdir && ...`. Relative
paths resolve from the project's checkout root; absolute paths are used as-is.

- **CLI**: pass `--workdir <dir>` to `add`, `edit`, or `branch add`, or update
  an extra branch with `webhookr branch set <project> <branch> workdir <dir>`.
- **TUI**: the Add/Edit wizard includes a dedicated **Workdir** step with a
  directory browser.
- **Web UI**: set **Working directory** on the project form or per branch row.

### Auto-detection & private repositories

When adding a project from an existing folder, `webhookr add` and the TUI Add
wizard auto-detect the git `origin` remote URL (sanitizing any embedded HTTP
credentials), the current branch, and the Compose file.

For private repositories over HTTPS, add a shared GitHub personal access token
with `webhookr github-key add` (alias `gh-key`: `list`, `add`, `remove`, `test`)
or set a per-project **access token** (web UI, `Source` section). Tokens are
handed to git through a credential helper that reads an environment variable,
so they never appear in the process list and are never written into the
checkout's `.git/config`.

If `--repository` is set and the project path does not exist, the first update
clones that branch into the path. Later updates fetch, check out, and
fast-forward the same branch.

### Deploying several branches from one repository

A project can deploy more than one branch from the same checkout. The project's
own branch is the **primary**; each **extra branch** carries its own preset or
command, working directory, compose file, profiles, env file, compose project
name, merge sources and database settings. Path, repository, secret,
credentials and triggers are shared, and so is the webhook URL.

A delivery for a branch checks that branch out in the shared worktree, pulls
it, and deploys with that branch's settings. Runs on one project never overlap,
so the branches take turns on the worktree.

```sh
# develop is the primary branch (custom command); add sandbox alongside it
webhookr branch add myapp sandbox \
  --preset compose_build \
  --workdir apps/sandbox \
  --compose-file docker-compose.sandbox.yml \
  --env-file .env.sandbox
webhookr run myapp --branch sandbox        # manual run of one branch
```

- **Env file.** Compose presets pass it as `--env-file`. Custom commands get its
  `KEY=VALUE` pairs in their environment, along with `WEBHOOKR_BRANCH`,
  `WEBHOOKR_PROJECT_ID`, `WEBHOOKR_ENV_FILE` and `WEBHOOKR_COMPOSE_PROJECT`.
- **Compose project name.** An extra branch deploys under `-p <id>-<branch>`
  unless you set one. Without a separate name, `--remove-orphans` on one branch
  would tear down the other branch's containers. The primary keeps Compose's
  default name unless you set one.
- **Token-mode senders** pick a branch with `POST /hooks/<id>?branch=<name>`.
  Without it they deploy the primary branch.
- **Redeploy without pulling** works for any branch. If the worktree is on
  another branch, webhookr checks out that branch's local ref, without
  fetching, so you get the code it last pulled. A branch that has never been
  pulled into the checkout needs one **Pull & deploy** first. After a
  rollback, redeploying the same branch keeps the rolled-back commit. The
  project page shows which branch the worktree is on.
- **Bind mounts.** A stack that bind-mounts the source sees whichever branch is
  checked out last.

Extra branches are managed in the web UI (**Extra branches** on the project
form), or with `webhookr branch list|add|remove|set`. The TUI shows them but
doesn't edit them.

## Deploy secrets

webhookr has two kinds of secret. The **webhook secret** shown by
`webhookr key` authenticates incoming deliveries — it is not used by deploys.
**Deploy secrets** are named environment values injected into a project's
deploys: database passwords, registry credentials, API keys — anything the
deploy command itself needs. They belong to the project, and every branch of
a multi-branch project shares the same set.

Secrets live in `secrets.json` next to `config.json`, outside the config
file, and webhookr keeps that file owner-only (mode `0600`).

Key names must look like environment variables — letters, digits and
underscores, not starting with a digit, at most 256 characters — and cannot
start with `WEBHOOKR_`, which webhookr reserves for its own injected
variables (`WEBHOOKR_BRANCH`, `WEBHOOKR_PROJECT_ID`, …).

### Injection

At the start of every run, forward deploy and rollback alike, the project's
secrets are set as environment variables on:

- the custom `sh -c` command — after the env file pairs, so a secret wins
  where the env file defines the same key;
- every `docker compose` invocation of the compose presets, and the compose
  invocations that dump and restore the database (deploys, manual backups and
  rollbacks).

Compose reads these variables when interpolating `${VAR}` references in the
compose file. A container only sees a value when the compose file references
it — through `${VAR}` interpolation or an `environment:` entry — so injecting
a secret alone does not put it inside a container. Secrets are never injected
into git commands.

The run log notes the injection without values: `# secrets: 3 injected
(DB_PASSWORD, REGISTRY_TOKEN, SMTP_KEY)`.

### Redaction

When a project has deploy secrets, the output of the deploy and compose
processes is filtered before it is written to the run log: every occurrence
of a secret value of four or more characters is replaced with `[redacted]`
(for a multi-line value, each of its lines of four or more characters as
well). Shorter values are left alone. Projects without secrets keep the
direct, unfiltered log path.

### Managing secrets

```sh
webhookr secrets list --id myapp            # keys, sources, updated times — never values
webhookr secrets set --id myapp SMTP_KEY 'smtp-password'
echo 'smtp-password' | webhookr secrets set --id myapp SMTP_KEY   # no value: read stdin
webhookr secrets get --id myapp SMTP_KEY    # print the raw value
webhookr secrets unset --id myapp SMTP_KEY
```

`secrets list` also shows the Infisical source (below) and the summary of the
last import. Values are only ever printed by `secrets get`.

In the web admin UI, the project page has a **Secrets** card: the keys with
their source (manual or Infisical) and updated time, a form to set a key, a
delete button per key, the last import summary, an **Import from Infisical**
button once a source is configured, and the **Infisical source** form.
Connections are managed under **Settings → Infisical**. Secret values are
never rendered anywhere in the UI, not even as masked prefixes.

### Infisical

A project can import its deploy secrets from
[Infisical](https://infisical.com) instead of entering them by hand. The
Infisical source is set per project, not per branch: every branch of a
multi-branch project deploys with the same secrets.

1. In Infisical, create a **Machine Identity** with the **Universal Auth**
   method and give it read access to the project's environment.
2. Add the connection:

   ```sh
   webhookr infisical add --id cloud \
     --client-id <client-id> \
     --site-url https://app.infisical.com
   ```

   Omitting `--client-secret` reads it from stdin — pipe it in
   (`echo '<client-secret>' | webhookr infisical add --id cloud
   --client-id <client-id>`). The site URL defaults to
   `https://app.infisical.com`; the EU cloud is `https://eu.infisical.com`,
   and a self-hosted instance uses its own URL. `webhookr infisical list`
   shows connections and which projects use them (never the client secret),
   `webhookr infisical test --id cloud` checks the login, and
   `webhookr infisical remove --id cloud` refuses while a project still uses
   the connection.
3. Point the project at a source:

   ```sh
   webhookr secrets source --id myapp \
     --connection cloud \
     --project-id <infisical-project-id> \
     --environment prod \
     --path / \
     --recursive true \
     --sync-on-deploy true
   ```

   `--environment` is the Infisical environment slug, `--path` the folder
   within the project (default `/`), and `--recursive true` includes nested
   folders. `--clear` removes the source again.
4. Import now with `webhookr secrets import --id myapp`, or let
   `--sync-on-deploy true` import at the start of every deploy.

Import behaviour:

- **Sync on deploy.** Every run with the flag on imports first; the run log
  records `# infisical: imported 5, removed 2` (plus `, skipped 1` when keys
  were skipped). A failed sync is logged as an error, the log then notes
  `# using the last imported secret values`, and the run continues with
  those values instead of failing.
- **Manual values win.** An import never overwrites a key you set yourself;
  it is skipped and reported as kept. Unset the key to take the imported
  value instead.
- **Removals are followed.** Keys that have disappeared from Infisical are
  removed from the project on the next import — but only keys an import
  wrote; manual values stay.
- **References and imports are expanded.** Fetching asks Infisical to expand
  secret references and include imported secrets, so the stored value is the
  resolved one.

## Rollback

Any past successful run can be redeployed as a rollback. webhookr fetches,
checks out the commit that run deployed — `git checkout --detach <sha>`, never
touching the branch — and re-runs the project's normal deploy preset. When the
project's database has backups on, the data from just before that run is
restored too.

A rollback is operator-only: web UI, CLI, or TUI — a webhook can never start
one. Afterwards the checkout sits detached at the old commit, and the next
push-triggered deploy checks the branch back out and fast-forwards, so a
rollback is transient by design. A dirty working tree is refused (git's own
error shows in the run log); webhookr never discards uncommitted work.

### From the web UI

Every run page for a `success` run with a recorded commit has a **Rollback to
this run** button. It opens a confirm page showing the commit, the preset that
will run, and the database dump that will be restored — or a note that no dump
was recorded and the rollback will be code-only. Confirming starts a new run.

### From the CLI and TUI

```sh
webhookr rollback <id>                    # most recent successful run
webhookr rollback <id> --to <run-or-sha>  # a specific run id or commit sha
webhookr rollback <id> --no-db --yes      # code only, no prompt
```

In the TUI, press `b` to replay the selected project's latest run, if it
succeeded. It shows the commit and what happens to the database, then asks.

### Database backups

Backups are the data half of a rollback, configured per project in the
`database` section:

| Setting | What it does |
| --- | --- |
| Mode | `auto` (default) — detect the database by asking `docker compose config` which services run Postgres, PostGIS, MySQL, or MariaDB. The file probed is the project's **database compose file**: the one picked on the project form (a file picker), defaulting to the preset's compose file for compose deployments — a **custom-command** project must pick one, or detection answers none. `manual` — override what detection got wrong: the engine (`kind`) and compose `service` you set are used verbatim, and any you leave blank are read from the database compose file; `off` — no backups, rollbacks are code-only. |
| Backups | On by default. Every forward deploy dumps the database **before** touching git, and a failed dump fails the deploy before any code change. |
| Keep | How many dumps to keep per project (default 5); the oldest are pruned once a new one lands. |

Dumps live under the state dir in `backups/<project>/`. Credentials resolve
inside the container (`$POSTGRES_USER`, `$MYSQL_ROOT_PASSWORD`, …) — never
stored or logged by webhookr. The project page shows the detected database,
every saved dump with its date and size, and a **Back up now** button for a
manual dump outside any deploy (`webhookr backup <ID>` does the same from the
shell; either is how you seed history for a project whose deploys predate
backups). A manual dump counts against `keep` like any other.

A rollback with a database first takes a `pre-rollback` safety dump of the
current state, then restores the dump taken immediately before the run being
undone — exactly the data state of the previously-good deploy. Postgres
restores by dropping and recreating the public schema; MySQL and MariaDB by
dropping and recreating the app database. If no dump was recorded for that
run, the rollback is offered as code-only and says so. Mongo and Redis
services can appear in a compose file but are not backed up in v1 — those
projects roll back code-only.

### Caveats

- **Auto-detection covers compose-managed databases only.** Dumps and restores
  run through the database's own compose service, so one that auto-detection
  misses must be named with `manual`, and a fully external managed database is
  out of scope.
- **Shared databases are not coordinated.** Two projects deploying against one
  database take independent dumps and can restore over each other's data.

## Web admin UI

An optional browser dashboard that does everything the TUI does — add, edit and
remove projects, reveal and rotate secrets, trigger deploys, watch run logs
stream live, and configure listeners and domains — with web forms instead of a
terminal wizard.

> **Set a password before exposing it.** Whoever can use this UI can set a
> project's deploy command and run it as the daemon's user, and can replace the
> webhookr binary. It has no login until you set a password. Keep `User=` in the
> systemd unit set to an account that is not root.

Off by default. Turn it on or change its port with:

```sh
webhookr web enable --port 9001          # or --addr 127.0.0.1:9001
webhookr web port 9002                   # update port (or host:port)
webhookr web password                    # set the login password
sudo systemctl restart webhookr
```

The password is 12 characters to 72 bytes, stored as a bcrypt hash. You can also
set it during [server setup](#server-setup) or under **Settings → Login**.
Changing it, or restarting webhookr, signs everyone out; otherwise a sign-in
lasts 7 days. If you forget it, run `webhookr web password` on the server.
Webhook endpoints never need it.

You can also toggle the Web UI and change its port/address under **Settings →
Listeners** in the Web UI or from the `[W]` screen in the TUI.

The UI runs inside the same `webhookr serve` process as the webhook listener.
Its port serves **both** surfaces: the dashboard at `/`, and webhooks at
`/webhook/<id>` (with `/hooks/<id>` kept as an alias) — so one hostname is
enough for everything.

### Reaching it

The default bind is `127.0.0.1:9001`, which keeps the admin UI off the LAN and
the server's public IP. Reach it through:

- **SSH tunnel**: `ssh -L 9001:127.0.0.1:9001 user@server`, then open
  `http://127.0.0.1:9001`.
- **Cloudflare Tunnel**: choose a public address in [server
  setup](#server-setup), or `webhookr route add admin.example.com 9001`.

Or behind your own reverse proxy (Nginx, Caddy, Traefik, etc.):

- **Separate hostnames** (recommended): proxy your public webhook domain (e.g.
  `https://hooks.example.com`) to the webhook listener (`127.0.0.1:9000` or
  `:9000`), and proxy an admin hostname (e.g. `https://deploy.example.com`)
  to `127.0.0.1:9001`. Tell webhookr your webhook domain
  with `webhookr domain set hooks.example.com`.
- **Single hostname**: proxy `https://deploy.example.com` to `127.0.0.1:9001`.
  If the proxy asks for a login of its own, exempt `/webhook/*` and `/hooks/*` so
  GitHub deliveries can reach them. Those paths stay
  protected by the per-project HMAC/token check.

For a quick look without persisting anything or exposing it at all:

```sh
webhookr serve --web --web-port 9001    # then browse http://127.0.0.1:9001
```

### Pages

| Page | What it does |
| --- | --- |
| `/` | Every project with its live status, a strip of recent runs (colour is the outcome, height the duration), and one-click deploy buttons. |
| `/projects/new`, `/projects/{id}/edit` | The whole project form on one page, optional sections collapsed with their current setting shown, with a server-side directory picker for the checkout path and working directory. |
| `/projects/{id}` | Deploy buttons and run history, with tabs for runs, branches, webhook URL and reveal-on-click secret, deploy secrets, backups, and configuration. |
| `/projects/{id}/workflow` | A ready-made GitHub Actions workflow and `curl` example for the project, and which pushed images deploy it. |
| `/domains` | Tunnel status, and the subdomains that lead to your apps. |
| `/registry` | Registry address, certificate expiry, and a new push password. |
| `/runs`, `/runs/{id}` | Run history, filterable by project and status, and a log view that streams while a deploy is running, then stops polling by itself. |
| `/settings` | Tabs for listeners (webhook port, web UI port/address, public domain), the login password, GitHub keys, Infisical, Telegram, Disk & cache cleanup, and the running build with an update button. |
| `/webhook/{id}` | The webhook receiver, on this same port. Not behind CSRF checks — it authenticates with the project secret instead. |

Requests that change anything are rejected unless the browser reports them as
same-origin, so a page on another site cannot drive the panel using your
browser session.

Destructive actions ask for confirmation first. The theme follows your system;
the button at the bottom of the sidebar pins it to light or dark.

There is no build step and no CDN: the UI is server-rendered HTML, and htmx plus
the stylesheet are compiled into the binary.

## TUI key bindings

Run `webhookr` with no arguments to open the terminal UI. It opens on your
projects: the list with each one's last run on the left, the selected
project's details and recent runs on the right. Every key acts on the selected
project, and `Enter` lists them all if you would rather pick than remember.

| Key | Action |
| --- | --- |
| `j` / `↓`, `k` / `↑` | Select a project |
| `Enter` / `?` | Open the action list |
| `u` | Clone/pull and deploy, then follow the log |
| `r` | Redeploy without pulling, then follow the log |
| `l` | View the latest run's log, live while it runs |
| `s` | Show the webhook URL and secret; `r` there rotates the secret |
| `b` | Roll back to the latest run, if it succeeded |
| `e` | Edit the project |
| `d` | Remove the project |
| `a` | Add a project (auto-detects remote, branch, and compose file) |
| `t` | Domains: subdomain routes, tunnel and registry status |
| `w` | Server settings: web UI, ports, public domain |
| `g` | Server settings, starting on the public domain |
| `c` | Clear cache (Docker build cache, unused Docker resources, old run logs) |
| `v` | Update webhookr to the published build |
| `q` | Quit |

Deploys, rollbacks, removals and secret rotation ask first. Quitting leaves a
running deploy going.

Editing opens on a review of the project: pick a row, press `Enter` to change
just that, and `s` to save. In a log, `space` / `PgUp` page, `g` / `G` jump to
the top or the end, and staying at the end follows new output.

## Clearing VPS cache

Repeated Docker builds accumulate BuildKit build cache, dangling `<none>`
images, stopped containers, unused networks, and old per-run log files. Free up
disk space from the CLI, TUI (`c`), or Web Admin UI (**Settings → Disk & cache**):

```bash
webhookr clear-cache --dry-run      # inspect Docker & run-log usage without deleting
webhookr clear-cache                # prune build cache, stopped containers, dangling images, unused networks & old run logs
webhookr clear-cache --all          # also remove all unused tagged Docker images
webhookr clear-cache --build-cache-only
webhookr clear-cache --docker-only  # skip webhookr run logs
webhookr clear-cache --logs-only    # skip Docker
```

Running containers and Docker volumes are **never** removed. Webhookr also keeps
the logs for any currently running deploy plus the newest 50 runs.

## Configuring a GitHub webhook

In your repo: **Settings → Webhooks → Add webhook**:

- **Payload URL**: `https://<domain>/hooks/<id>` (when a public domain is set) or `http://<vps-ip>:9000/hooks/<id>`
- **Content type**: `application/json`
- **Secret**: the project's deploy key / secret (`webhookr key <id>`)

webhookr verifies the `X-Hub-Signature-256` header against the project's secret
before running anything.

### Deployment triggers

Deliveries are branch-aware: a `push` only triggers when it targets the
project's configured branch, and a merge only when it lands on that branch. A
push to some other branch no longer causes a redundant deploy of the configured
one.

By default a project deploys on **every** such delivery. Narrow it per project
by picking which events trigger a deploy:

- **Push** — a `push` to the configured branch, including the merge commit
  pushed after a PR merge.
- **Merge** — a `pull_request` event that was closed and merged. Needs the
  **`pull_request`** event enabled in your GitHub webhook settings (the default
  `push`-only webhook will not fire it).

Leave both unticked to keep the default (every delivery). A `ping` delivery
never triggers a deploy. If both are selected, a PR merge fires two deliveries;
the second is refused by webhookr's one-run-at-a-time lock, so only one deploy
starts.

Merges can be narrowed further by source branch: **Merge from branches** lists
the PR head branches whose merges may trigger a deploy — e.g. set it to
`develop` and only merges from `develop` deploy. Empty (the default) accepts
any merge; the push trigger is not affected by it.

Set triggers in any of the three surfaces — web admin UI (**Deployment
triggers** on the project form), CLI (`webhookr add --trigger-event push
--trigger-event merge --merge-source develop`, or omit on `edit` to leave
unchanged), or the TUI wizard's **Triggers** step (Tab edits the branch list).

## GitHub commit status

webhookr can report each deploy back to GitHub as a **commit status**, so the
commit you pushed shows the pending dot, green check or red X on the repository
page, the commits list and any pull request that contains it. **Details**
opens that run's log. Off by default; turn it on per project in the web admin
UI under `GitHub commit status`:

| Setting | What it does |
| --- | --- |
| Report deploy results | The master switch for this project. |
| Status token | A token that can **write commit statuses**. Leave blank to reuse the project's access token. |
| Context | The label GitHub shows beside the status. Defaults to `webhookr/<id>`. |

The token needs `repo:status` on a classic personal access token, or
**Commit statuses: write** on a fine-grained one scoped to the single
repository. `repo:status` is deliberately narrow — it grants no access to the
repository's code. A fine-grained token scoped only to read contents (the right
scope for cloning) **cannot** write statuses, which is why this is a separate
field; when one token covers both, leave it blank and the access token is used.
The default context is per project, so two webhookr projects deploying from
one repository do not overwrite each other's indicator.

What gets posted: `pending` when the deploy starts; `success` when it finishes
(e.g. `deployed in 47s`); `failure` when it exits non-zero (described with the
last line of its output); `error` when the source could not be fetched at all.
The status lands on the commit named in the push payload when the push was to
the project's branch, and on `git rev-parse HEAD` otherwise — including manual
deploys, so a redeploy after a fix clears a stale red X. If the pull moves HEAD
past the announced commit, both get the final status so nothing is left
`pending` forever. A push that arrives while a project is already deploying is
refused and gets a terminal `error`; the in-flight run's own `git pull` picks
that commit up anyway and supersedes the `error`.

Posting a status can never fail or delay a deploy — anything that goes wrong is
written into the run log as a `# github status:` line and otherwise ignored.

The **Details** link points at `/runs/<run-id>` on the admin UI, using its
configured public hostname (or the top-level public domain when both share one
host). With only a loopback address the link is omitted rather than pointing at
`127.0.0.1`; a separate webhook-only hostname is never used for it. Following
the link goes through your reverse proxy's authentication normally.

### GitHub Enterprise

Derived from the repository URL, with nothing to configure: a `github.com`
remote uses `api.github.com`, and any other host is treated as GitHub
Enterprise Server at `https://<host>/api/v3`.

## Telegram notifications

webhookr can post each deploy to a **Telegram** chat through a bot you own:
`🚀` when a run starts, `✅` when it succeeds, `❌` when it fails — quoting the
tail of the run log on a failure. Off by default, and global: one bot and one
chat for every project, configured under **Settings** in the web admin UI.

| Setting | What it does |
| --- | --- |
| Notify a Telegram chat about deploys | The master switch. |
| Bot token | A token from [@BotFather](https://t.me/BotFather). Stored like the other secrets: the form never echoes it back, blank keeps the stored one. |
| Chat id | The chat to post to. Group chats have negative ids; `@channelname` also works. |

To find a group's chat id: create the bot with @BotFather, **add it to the
group**, send any message in the group, then open
`https://api.telegram.org/bot<token>/getUpdates` and read `message.chat.id` —
it will start with `-100`.

The `started` message carries the project, run, commit, and trigger
(`push by alice`, `merge by alice`, `web UI`, …); the finished messages carry
the duration and result (or the error and tail of the log on failure), with the
trigger beside the commit. When the admin UI has a public hostname, each
message ends with a link to that run's log page; with only a loopback address
the link is omitted. Posting a message can never fail or delay a deploy —
anything that goes wrong is written into the run log as a `# telegram:` line
and otherwise ignored. The final message is retried once; the `started`
message is not, since the final one supersedes it minutes later anyway.

The bot token lives in `config.json` alongside the other secrets, in a file
webhookr keeps owner-only.

## `token` verify mode

For non-GitHub senders, set the project's `verify_mode` to `token`
(`webhookr add --verify-mode token`, or `webhookr edit --verify-mode token`)
and send the secret in a header:

```
X-Webhookr-Key: <secret>
```

Any `POST` to the hook URL carrying the correct `X-Webhookr-Key` header
triggers the deploy.

## Reverse proxy & public domain

Expose webhookr's listener behind your own reverse proxy (Nginx, Caddy, Traefik,
etc.) with TLS, then tell webhookr your public domain so generated webhook URLs
(`https://<domain>/hooks/<id>`) match across `add`, `key`, `show`, `status`,
TUI, and Web UI:

```sh
webhookr domain set hooks.example.com   # store public domain
webhookr domain                         # show current domain
webhookr domain clear                   # revert to raw listen address
```

You can also edit the public domain from the TUI (`[G]` or `[W]`) or in the
Web UI under **Settings → Listeners → Public domain**. If you also expose the
web admin UI, [set a password](#web-admin-ui) first. With a [Cloudflare
Tunnel](#server-setup) you need none of this; setup sets the domain itself.

## Files

- **Config**: `~/.config/webhookr/config.json` on Linux (override with
  `WEBHOOKR_CONFIG` or `WEBHOOKR_CONFIG_DIR`).
- **Server credentials** (Cloudflare and registry tokens): encrypted in
  `vault.json` next to the config, with the key in the state directory below.
- **Logs / run history**: `~/.local/share/webhookr/` on Linux (override with
  `WEBHOOKR_STATE_DIR`). Per-run logs live under
  `~/.local/share/webhookr/logs/runs/<run-id>.log`, indexed by
  `~/.local/share/webhookr/runs.json`.
- **Database backups**: `~/.local/share/webhookr/backups/<project>/` when
  backups are on, pruned past the project's `keep` count.

## Deploying with systemd

```sh
./deploy/install.sh
```

The script builds the release binary, installs it to `/usr/local/bin/webhookr`,
installs the `webhookr.service` unit, and enables/starts it. The daemon runs in
the foreground under systemd with `Restart=always`. Before starting, edit
`deploy/webhookr.service` to uncomment and set `User=`/`Group=` to the account
that owns the project checkouts (they must be writable by that user).
