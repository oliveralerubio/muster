# Add your next machine with one line

The fastest way to sync two machines needs no Git hosting, account or SSH key,
and asks no questions.

On the first machine:

```sh
curl -fsSL https://raw.githubusercontent.com/oliveralerubio/muster/main/install.sh | sh
```

The installer installs `git` if it is missing (as root, or with `sudo` when it
needs no password), adds `~/.local/bin` to your shell profile, and runs
`muster start`. That creates your fleet, imports what your agents already use
(instructions, MCP servers, skills, subagents), applies it, shows the recovery
key once, and prints one line like this:

```text
To add another machine, run this there (works once, for the next hour):

  curl -fsSL https://raw.githubusercontent.com/oliveralerubio/muster/main/install.sh | MUSTER_INVITE=mj1... sh
```

Paste that line on the second machine. It installs Muster, joins the fleet and
applies its skills, MCP servers and secrets. Need another invite later? Run
`muster hub invite` on any machine that serves the fleet. Muster already installed
on the new machine? Run `MUSTER_INVITE=mj1... muster join` there (`muster join mj1...` works too, but shows the invite in the process list while it runs).

## How it works

`muster hub invite` makes the first machine the fleet's **hub**: it keeps a bare
copy of the config repository in its state directory, makes it the repo's
`origin`, and serves it to invited machines (`muster hub serve`, started in the
background; every `muster sync` there starts it again if it stopped). The hub
listens on TCP port 47390 (or a free port when that one is taken) on every
interface.

Every connection is an encrypted [Noise](https://noiseprotocol.org) `IK`
channel (X25519, ChaCha20-Poly1305, SHA-256):

- The **invite** carries the hub's public key, its addresses and a random
  128-bit secret. A machine that is not the hub cannot answer for that key, so
  a joining machine never talks to an impostor.
- The secret works **once, for one hour**, and never crosses the network in
  clear. The hub stores only its SHA-256.
- With a valid secret the hub writes the new machine's enrollment request and
  **approves it itself**, so its vault groups are re-encrypted for the new
  machine. It then tells the new machine the fleet signer, which the new
  machine pins before it accepts any history, exactly like `--expect-signer`.
- The hub also sends the code its own machine approved itself (hooks, MCP
  servers, AI providers, managed files, agent builds). The new machine applies
  without asking only when everything it would ask about is exactly that
  code; anything else (a change the hub never applied, or one meant for agents
  the hub does not run) waits for the new machine's own approval (`muster
  sync` in a terminal).
- The invite travels in the `MUSTER_INVITE` environment variable, never in a
  process's arguments, so other accounts on a shared machine cannot read it
  from the process list.
- A join cut off after the hub admitted the machine can simply be run again,
  even with the invite already used: the hub recognises the machine's key.
- Only one hub runs per machine, and it keeps its port across restarts so
  machines that joined keep reaching it.
- After that the hub serves Git only to the static keys it admitted whose
  machine is still in the fleet with the same age key. `muster revoke` or
  `muster machine rm` therefore also closes the hub to that machine.

Git reaches the hub through the remote helper `git-remote-muster` (this same
binary, linked as `<state>/bin/git-remote-muster`), so the joining machine's
remote is `muster://<address>:<port>`. Signed fleet state, pins and every
other check run on each pull as with any Git remote.

When another machine pushes, the hub runs `muster sync` on itself, so a secret
added on the second machine reaches the first one on its own. The second
machine picks up changes on its next `muster sync` (or on its schedule, see
`muster schedule enable`).

## A machine that joined before the fleet was signed

A machine enrolled before signed fleet state existed has no signing key in
`muster.toml`. It can read the secrets it was given but cannot change secrets
or governance. Its `muster sync` publishes the key it holds and says so
(`signing_key_pending`). On an admin machine, `muster sync` shows the request
and its fingerprint. Check that `muster trust show` on the other machine
prints the same fingerprint, then run:

```sh
muster approve <machine>
```

After its next `muster sync`, the machine can make changes.

## Limits

- The hub must be on and reachable from the other machines (same network, a
  VPN such as Tailscale, or a forwarded port). The invite lists the addresses
  the hub found; set `MUSTER_HUB_ADDRS` (comma-separated `ip` or `ip:port`)
  before `muster hub invite` to put others first.
- A fleet that already syncs through its own Git remote keeps it: `muster
  invite` refuses and names the `muster join <url>` command to use instead.
- A team fleet that needs more than one admin approval cannot admit machines
  through an invite; approve them with `muster approve`.
