# nanobot architecture

nanobot is a general **agent harness framework**. Given a domain engine, a
tool set and a project container, it provides a runnable harness: turn/step
agent loop, event-sourced session log, guarded tool pipeline, approvals,
plan state machine, LLM adapter seam, skill runner, assembly/configuration,
a gpui workbench shell and a scripted plugin surface.

The framework is domain-agnostic. It ships no domain engine, no domain tools,
no domain project schema and no domain persona. A product supplies those and
implements the contracts below.

## Layers

```
┌─ Product layer (outside the framework) ───────────────────────────┐
│ domain engine / domain tools / domain verifier / skill packs      │
│ product persona / project manifest fields / product UI surfaces   │
└───────────────┬───────────────────────────────────────────────────┘
                │ framework contracts (tool executor, persona, skills,
                │ project paths, account provider, SessionView, …)
┌───────────────▼─ Shell layer (nanobot-ui / nanobot-rhai) ──────────┐
│ gpui workbench shell (session workspace, conversation, plan/      │
│ approval/clarify bars, composer, panel dock)                      │
│ Rhai script plugin host (manifest → panels/views/commands)        │
│ viewport slot (shared gpui-gpu-view dependency)                   │
└───────────────┬───────────────────────────────────────────────────┘
                │ session events / approval channel / command routing
┌───────────────▼─ Kernel layer (GUI-free, domain-free) ─────────────┐
│ telemetry / cordis / llm / session / tools / agent / skills /      │
│ auth / boot                                                        │
└────────────────────────────────────────────────────────────────────┘
```

### Kernel crates

| crate | responsibility |
|---|---|
| `nanobot-telemetry` | dependency-free instrumentation seam |
| `nanobot-cordis` | plugin kernel: `Context`, `Events`, `Fiber`, `Disposable` |
| `nanobot-llm` | provider-agnostic streaming LLM seam (`LlmAdapter`), runtime routing, block assembly, retries/cost accounting |
| `nanobot-session` | append-only event log, monotonic seq, trajectory projection, JSONL/OPFS persistence, fork/recovery |
| `nanobot-tools` | tool registry, JSON-schema validation/coercion, three dispatch waterfalls, approval policy, generalized tool contracts |
| `nanobot-agent` | `Agent` loop, dual-queue inbox, turn/step driver, plan state machine, compaction, deferred context |
| `nanobot-skills` | manifest → listener runner; ships no skill packages |
| `nanobot-auth` | account-provider seam implementations: OAuth device flow, auth-code + PKCE, offline license, shared Supabase session adapter |
| `nanobot-boot` | `Harness`/`HarnessBuilder` assembly, `harness.toml` identity, CLI/selfcheck modes, project container, settings, diagnostics |

### Shell crates

| crate | responsibility |
|---|---|
| `nanobot-rhai` | Rhai script plugin host: `plugin.toml` manifests declare panels, views, commands and toolbar items; isolated loading; capability gates |
| `nanobot-ui` | gpui workbench shell over generic `SessionView` / `WorkspaceView` / `ViewportSlot` contracts; product panels and script panels share a panel dock |

The render/viewport mechanism is consumed from the independent `gpui-gpu-view`
crate (via `product-kit`) as a Cargo git dependency; it is not part of the
kernel and does not drag GPU dependencies into it.

## Contracts between framework and product

1. **Tool execution**: `nanobot_tools::ToolPipeline` validates arguments and
   applies approval; a product implements `nanobot_agent::ToolExecutor` (or
   supplies a service-backed executor) to run domain tools. Tool names and
   schemas are product data.
2. **Persona and skills**: `Agent` starts with a domain-neutral default
   persona. A product installs its standing instructions with
   `Agent::set_persona` / `HarnessBuilder::with_persona`, and may contribute
   additional prompt sections via skill manifests.
3. **Identity and project paths**: `harness.toml` supplies a product identity
   (`id`, `name`, provider defaults, approval default); `ProjectPaths::named`
   lets a product choose its manifest and state-directory names. The neutral
   defaults are `project.toml` and `.harness/`.
4. **Accounts**: `AccountProvider` is a local-state seam for entitlement
   decisions; network sign-in flows are explicit async methods scheduled by the
   app. The framework never authenticates on its own.
5. **Session projection and UI**: a product implements `SessionView`,
   `WorkspaceView`, optional sidebar projections and `ViewportSlot`; the shell
   renders them and forwards user actions through callbacks.
6. **Plugins**: script plugins declare panels/views/commands/toolbar items in
   their manifest and are loaded independently, so one bad plugin cannot stop
   the others.

## Invariants

- Kernel crates (`nanobot-telemetry`, `nanobot-cordis`, `nanobot-llm`,
  `nanobot-session`, `nanobot-tools`, `nanobot-agent`, `nanobot-skills`,
  `nanobot-auth`, `nanobot-boot`) are GUI-free and domain-free: no `gpui`,
  no `wgpu`, no product UI or domain crate dependencies.
- Product crates may depend on kernel crates, never the reverse.
- The session event log is the source of truth; history is derived from it and
  compactions are projection records, not rewrites of the log.
- Tool arguments are validated/coerced by the pipeline before reaching an
  executor; a tool's declared approval requirement is enforced by the pipeline.
- A product persona overrides the framework's neutral default; the default
  prompt contains no domain identity.
- Network/account operations are explicit; account/entitlement checks answer
  from local state only.

## Repository layout

```
crates/
  nanobot-telemetry/ dependency-free telemetry seam
  nanobot-cordis/    plugin kernel
  nanobot-llm/       LLM adapter seam + stream assembly + adapters
  nanobot-session/   event log + projection + persistence + fork
  nanobot-tools/     registry + validation + waterfalls + approval
  nanobot-agent/     agent loop + inbox + plan state machine
  nanobot-skills/    skill manifest runner
  nanobot-auth/      auth backends behind the account seam
  nanobot-boot/      Harness assembly + harness.toml + CLI/selfcheck + container
  nanobot-rhai/      Rhai script plugin host
  nanobot-ui/        gpui workbench shell + panel dock
.vendor/             gpui-fast shims and patched gpui-rhai
```

## Development

```bash
cargo check --workspace
cargo test --workspace
```

## Licensing

Every framework crate is MIT (see `LICENSE`). Plugins and product packages are
separate works and may carry their own licenses; the framework reads only the
plugin manifest's declared permissions and treats the rest as opaque.
