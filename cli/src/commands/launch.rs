//! `hedos launch <harness>` — run a coding harness against a gateway served for
//! the life of that harness.
//!
//! The gateway binds an ephemeral port in this process, so there is nothing to
//! start first and no port to collide with. When the harness exits, the gateway
//! stops and its exit code becomes ours.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use clap::Args;
use gateway::GatewayScopes;
use gateway::auto_route::AutoRoute;
use gateway::server;
use kernel::records::{Capability, JsonValue, ModelRecord};
use kernel::routing::{ByTier, feature};
use runtime::settings::{DEFAULT_ROUTE_NAME, ROUTING_OFF, RoutingSettings};
use tokio::sync::oneshot;

use crate::error::CliError;
use crate::support::harnesses::{self, HarnessSpec, OfferedModel};
use crate::support::interactive;
use crate::support::output::Out;
use crate::support::payload;
use crate::support::serving;
use crate::support::session::{self, Session};
use crate::support::spinner::Spinner;

/// Arguments for `launch`.
#[derive(Args)]
pub struct LaunchArgs {
    /// The harness to launch. Omit to pick one interactively.
    harness: Option<String>,
    /// The model to serve it (name, alias, or id), or `auto` to route each
    /// request between the models `hedos route` set. Omit to pick one.
    #[arg(short, long)]
    model: Option<String>,
    /// Arguments passed through to the harness, after `--`.
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    passthrough: Vec<String>,
}

/// Run the `launch` command; blocks until the harness exits.
pub async fn run(args: LaunchArgs, out: &Out) -> Result<(), CliError> {
    let spec = choose_harness(out, args.harness.as_deref())?;
    let program = locate(spec)?;

    let session = Session::open()?;
    let shelf = session.shelf_or_discover().await?;
    let warm = session.warm_set_anywhere(&shelf).await;
    let auto = AutoRoute::from_settings(&session.settings.routing);
    if let Some(requested) = args.model.as_deref() {
        if let Some(auto) = auto.as_ref().filter(|auto| auto.answers(requested)) {
            let status = launch(
                &session,
                spec,
                &program,
                LaunchModel::Auto(auto),
                &args.passthrough,
                out,
            )
            .await?;
            return exit_result(status, spec);
        }
        // A model of that name still launches as itself.
        if auto.is_none()
            && requested == DEFAULT_ROUTE_NAME
            && session::resolve(requested, &shelf, None).is_err()
        {
            return Err(CliError::new(ROUTING_OFF));
        }
    }

    // Routing, when on, is offered first in the picker, as the gateway lists it.
    let listed = auto
        .as_ref()
        .filter(|_| args.model.is_none())
        .and_then(|auto| auto.listing(&shelf, &GatewayScopes::all()));
    let offered: Cow<[ModelRecord]> = match &listed {
        Some(listed) => Cow::Owned(
            std::iter::once(listed.clone())
                .chain(shelf.iter().cloned())
                .collect(),
        ),
        None => Cow::Borrowed(&shelf),
    };

    // Tool calling is what every harness but aider drives the model through, so
    // the picker offers only tool-capable models for those. An explicit `-m`
    // still resolves against the whole shelf, so a named model that can't do
    // tools gets the precise pre-flight reason rather than "no such model".
    let pick_capability = if args.model.is_some() {
        Capability::chat()
    } else {
        spec.needed_capability()
    };
    let record = interactive::choose_model(
        out,
        args.model.as_deref(),
        &offered,
        Some(&pick_capability),
        &format!("model for {}", spec.display),
        &warm,
    )?;
    let picked_auto = listed
        .as_ref()
        .is_some_and(|listed| listed.id == record.id && listed.alias == record.alias);
    let chosen = match &auto {
        Some(auto) if picked_auto => LaunchModel::Auto(auto),
        _ => LaunchModel::Record(record),
    };
    let status = launch(&session, spec, &program, chosen, &args.passthrough, out).await?;
    exit_result(status, spec)
}

/// What a launched harness is served: one model, or the `auto` model routing
/// between the two `hedos route` set.
#[derive(Clone, Copy)]
pub(crate) enum LaunchModel<'a> {
    /// One model on the shelf.
    Record(&'a ModelRecord),
    /// The routed `auto` model.
    Auto(&'a AutoRoute),
}

/// Serve `chosen` to `spec` (the binary at `program`) on an ephemeral gateway
/// until the harness exits, and return how it exited. Shared by the command
/// and `hedos shelf`. The picker list comes from the live shelf, so a caller's
/// older snapshot never reaches the harness.
pub(crate) async fn launch(
    session: &Session,
    spec: &HarnessSpec,
    program: &Path,
    chosen: LaunchModel<'_>,
    passthrough: &[String],
    out: &Out,
) -> Result<std::process::ExitStatus, CliError> {
    let shelf = session.shelf().await;
    let needed = spec.needed_capability();
    // The models offered inside the harness's own picker: the same tool-capable
    // set, so switching models there can't land on one that won't work either.
    let window = |record: &ModelRecord| session.kernel.context_window(record, &Capability::chat());
    let mut available: Vec<OfferedModel> = shelf
        .iter()
        .filter(|record| record.capabilities.contains(&needed))
        .map(|record| offered(record, window(record)))
        .collect();

    let configured;
    let auto = match chosen {
        LaunchModel::Auto(auto) => Some(auto),
        LaunchModel::Record(_) => {
            configured = AutoRoute::from_settings(&session.settings.routing);
            configured.as_ref()
        }
    };
    let tiers = auto
        .map(|auto| auto.resolved(&shelf, &GatewayScopes::all()))
        .unwrap_or_default();
    if let Some(auto) = auto
        && let Some(routed) = offered_auto(auto, &tiers, &needed, window)
    {
        available.insert(0, routed);
    }
    let light = auto.and_then(|auto| light_model(auto, &tiers, &needed));

    let model = match chosen {
        LaunchModel::Record(record) => {
            preflight(session, record, spec, out).await?;
            record.wire_id().to_owned()
        }
        LaunchModel::Auto(auto) => {
            preflight_routed(session, auto, &tiers, spec, &needed, out).await?;
            auto.name().to_owned()
        }
    };

    let max_inference = session.settings.gateway.max_concurrent_inference.max(1) as usize;
    let audit_dir = session.dirs.sub("gateway");
    let config_dir = session.dirs.sub("launch");

    let listener = serving::bind(0).await?;
    let port = listener.local_addr()?.port();
    let plan = spec.plan(port, &model, &available, light.as_deref(), &config_dir);

    materialize(&plan, &config_dir)?;
    let (server_task, stop) = serve_for_launch(
        Arc::clone(&session.kernel),
        &audit_dir,
        max_inference,
        &session.settings.routing,
        listener,
    );

    out.line(&format!(
        "{} · {model} · gateway on 127.0.0.1:{port}",
        spec.display
    ));
    out.json(&serde_json::json!({
        "harness": spec.key,
        "model": model,
        "port": port,
        "dialect": spec.dialect.as_str(),
    }));

    // Ctrl-C belongs to the harness: it is the foreground TUI, and the same SIGINT
    // reaches it directly. Holding a handler here keeps the default disposition
    // from killing this process — and the gateway with it — out from under a
    // child that meant to handle the interrupt itself.
    let interrupt_guard = tokio::spawn(async {
        loop {
            if tokio::signal::ctrl_c().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    });

    let status = spawn_harness(program, spec, &plan, passthrough).await;
    interrupt_guard.abort();
    for path in &plan.transient {
        let _ = std::fs::remove_file(path);
    }
    let status = status?;
    let _ = stop.send(());
    if let Ok(Err(error)) = server_task.await {
        out.err(&format!("gateway stopped with an error: {error}"));
    }
    Ok(status)
}

/// Write the plan's generated config files under `config_dir`.
fn materialize(plan: &harnesses::LaunchPlan, config_dir: &Path) -> Result<(), CliError> {
    if plan.files.is_empty() {
        return Ok(());
    }
    create_config_dir(config_dir)?;
    for (path, contents) in &plan.files {
        write_config(path, contents)?;
    }
    Ok(())
}

/// Create `config_dir`, owner-only on Unix — it carries the gateway's URL and
/// placeholder token, unreadable to other local accounts on a shared host. A
/// pre-existing dir with looser permissions is tightened best-effort; only the
/// creation itself is fatal.
fn create_config_dir(config_dir: &Path) -> Result<(), CliError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(config_dir)
            .map_err(|error| {
                CliError::new(format!(
                    "could not create {} — {error}",
                    config_dir.display()
                ))
            })?;
        let _ = std::fs::set_permissions(config_dir, std::fs::Permissions::from_mode(0o700));
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(config_dir).map_err(|error| {
            CliError::new(format!(
                "could not create {} — {error}",
                config_dir.display()
            ))
        })
    }
}

/// Serve the gateway on `listener` until the returned sender fires (or drops).
fn serve_for_launch(
    kernel: Arc<runtime::facade::Kernel>,
    audit_dir: &Path,
    max_inference: usize,
    routing: &RoutingSettings,
    listener: tokio::net::TcpListener,
) -> (
    tokio::task::JoinHandle<std::io::Result<()>>,
    oneshot::Sender<()>,
) {
    let router = serving::router(kernel, audit_dir, max_inference, routing);
    let (stop, stopped) = oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        server::serve_with_shutdown(listener, router, async {
            let _ = stopped.await;
        })
        .await
    });
    (task, stop)
}

/// The harness's exit status as ours.
fn exit_result(status: std::process::ExitStatus, spec: &HarnessSpec) -> Result<(), CliError> {
    match status.code() {
        Some(0) => Ok(()),
        Some(code) => Err(CliError::with_code(
            format!("{} exited with status {code}", spec.display),
            code,
        )),
        // A signal death has no exit code. Ctrl-C is the supported way to leave
        // the harness, so SIGINT stays a quiet success; any other signal
        // (SIGSEGV, SIGKILL) exits with the conventional 128+signal rather than
        // reading as success to whatever wraps `hedos launch`.
        None => {
            #[cfg(unix)]
            {
                use std::os::unix::process::ExitStatusExt;
                const SIGINT: i32 = 2;
                if let Some(signal) = status.signal()
                    && signal != SIGINT
                {
                    return Err(CliError::with_code(
                        format!("{} was killed by signal {signal}", spec.display),
                        128 + signal,
                    ));
                }
            }
            Ok(())
        }
    }
}

/// Check the model can actually serve the harness, before the harness starts.
///
/// Two gates. First the same capability check the gateway applies to every
/// request: a tool-needing harness requires the `tools` capability, refused
/// here with the precise reason instead of as a 400 on every request inside
/// the harness. The probe below can't catch this case on its own — a Python
/// sidecar serves a tools request even for a model whose template declares
/// none (falling back to a generic tool prompt), so a probe through one
/// "succeeds" against a model the gateway will refuse.
///
/// Then one throwaway request shaped like the ones the harness will send. This
/// catches the failures only the runtime can report: a backend that is down (a
/// stopped Ollama daemon, an out-of-memory GPU), and a tool refusal from a
/// model whose template we couldn't read up front — Ollama, for one, keeps
/// some chat templates inside the GGUF rather than on disk. It also leaves the
/// model loaded, so the first real request is warm.
async fn preflight(
    session: &Session,
    record: &ModelRecord,
    spec: &HarnessSpec,
    out: &Out,
) -> Result<(), CliError> {
    if spec.needs_tools && !record.capabilities.contains(&Capability::tools()) {
        return Err(CliError::new(no_tools_reason(record, spec)));
    }
    if let Some(note) = tight_window_note(record, spec) {
        out.err(&note);
    }

    let mut spinner = Spinner::start(out);
    spinner.set(&format!("checking {}", record.display_name()));

    let mut payload = payload::chat(vec![payload::message("user", "hi")], Some(1));
    if spec.needs_tools {
        payload.insert("tools".to_owned(), JsonValue::Array(vec![probe_tool()]));
    }

    let result = async {
        let mut stream = session
            .kernel
            .invoke(&record.id, Capability::chat(), JsonValue::Object(payload))
            .await?;
        while let Some(chunk) = stream.recv().await {
            chunk?;
        }
        Ok::<(), CliError>(())
    }
    .await;
    spinner.clear();

    result.map_err(|error| {
        let hint = if spec.needs_tools && mentions_tools(&error.message) {
            format!(
                "\n  {} drives the model through tool calls, so it needs a model that supports them.\n  Try `hedos ls --capability tools` and pick another, or use aider, which does not need tools.",
                spec.display
            )
        } else {
            String::new()
        };
        CliError::new(format!(
            "{} can't serve {} — {}{hint}",
            record.display_name(),
            spec.display,
            error.message
        ))
    })
}

/// Preflight both routed models: each that can serve the harness is checked
/// and warmed as a single model would be, and one that cannot is named, since
/// every request it would have taken goes to the other.
async fn preflight_routed(
    session: &Session,
    auto: &AutoRoute,
    tiers: &ByTier<Option<ModelRecord>>,
    spec: &HarnessSpec,
    needed: &Capability,
    out: &Out,
) -> Result<(), CliError> {
    let mut serving = 0;
    for (tier, resolved) in tiers.iter() {
        let Some(record) = resolved else {
            out.err(&format!(
                "{} ({tier}) is not ready, so {} sends everything to the other model",
                auto.configured(tier),
                auto.name()
            ));
            continue;
        };
        if !record.can(needed) {
            out.err(&format!(
                "{} ({tier}) lacks {}, so every {} request goes to the other model",
                record.display_name(),
                feature(needed),
                spec.display
            ));
            continue;
        }
        preflight(session, record, spec, out).await?;
        serving += 1;
    }
    if serving == 0 {
        return Err(CliError::new(format!(
            "neither model {} routes between can serve {}",
            auto.name(),
            spec.display
        )));
    }
    Ok(())
}

/// `record` as a harness is offered it, with the `window` its requests are
/// budgeted against. The id must be the one `/v1/models` advertises, or the
/// gateway cannot resolve what the harness sends back.
fn offered(record: &ModelRecord, window: Option<i64>) -> OfferedModel {
    OfferedModel {
        id: record.wire_id().to_owned(),
        window,
        sees: record.can(&Capability::see()),
    }
}

/// The `auto` model as a harness is offered it, when either routed model is
/// ready. It reports what holds whichever model a request lands on: the
/// smaller window, and sight only when both see. A model that cannot serve the
/// harness takes none of its requests, so it does not count, unless neither
/// can.
fn offered_auto(
    auto: &AutoRoute,
    tiers: &ByTier<Option<ModelRecord>>,
    needed: &Capability,
    window: impl Fn(&ModelRecord) -> Option<i64>,
) -> Option<OfferedModel> {
    let ready: Vec<&ModelRecord> = tiers
        .iter()
        .filter_map(|(_, record)| record.as_ref())
        .collect();
    let serving: Vec<&ModelRecord> = ready
        .iter()
        .copied()
        .filter(|record| record.can(needed))
        .collect();
    let counted = if serving.is_empty() { ready } else { serving };
    if counted.is_empty() {
        return None;
    }
    let offers: Vec<OfferedModel> = counted
        .into_iter()
        .map(|record| offered(record, window(record)))
        .collect();
    let windows: Option<Vec<i64>> = offers.iter().map(|offer| offer.window).collect();
    Some(OfferedModel {
        id: auto.name().to_owned(),
        window: windows.and_then(|windows| windows.into_iter().min()),
        sees: offers.iter().all(|offer| offer.sees),
    })
}

/// The model a harness hands its light background work (titles, summaries,
/// commit messages) while routing is on: `auto` itself, whatever model the
/// harness opens on. Short title turns route small anyway, and some of that
/// work is not light at all (Claude Code's subagents run on this slot with the
/// whole tool list), so it keeps routing's fallbacks. Only when one of the two
/// models can drive the harness.
fn light_model(
    auto: &AutoRoute,
    tiers: &ByTier<Option<ModelRecord>>,
    needed: &Capability,
) -> Option<String> {
    tiers
        .iter()
        .any(|(_, record)| record.as_ref().is_some_and(|record| record.can(needed)))
        .then(|| auto.name().to_owned())
}

/// The window below which a harness's opening request — its system prompt plus
/// the schemas of every tool it registers, commonly north of 10k tokens —
/// is unlikely to fit.
const COMFORTABLE_WINDOW: i64 = 16_384;

/// A pick-time warning when the model's known context window is too small for
/// a harness's opening prompt; `None` when the window is unknown or roomy. A
/// warning, not a refusal: a stripped-down harness config may still fit. Goes
/// through the kernel's window policy, so a builtin model warns even on a
/// shelf whose record predates the window hint.
fn tight_window_note(record: &ModelRecord, spec: &HarnessSpec) -> Option<String> {
    let window = kernel::profiles::effective_window(record, None)?;
    if window >= COMFORTABLE_WINDOW {
        return None;
    }
    Some(format!(
        "note: {}'s context window is {window} tokens, and {}'s opening prompt often runs past that — expect \"context window\" errors; a model with more room will seat it better",
        record.display_name(),
        spec.display
    ))
}

/// Why a model without the `tools` capability can't serve `spec`, phrased by
/// cause: a chat template that declares no tools, or a runtime that never
/// forwards them.
fn no_tools_reason(record: &ModelRecord, spec: &HarnessSpec) -> String {
    let why = if record.supports_tools == Some(false) {
        format!(
            "{}'s chat template does not declare tool calls",
            record.display_name()
        )
    } else {
        let runtime = record
            .runtime
            .id
            .as_ref()
            .map_or("its runtime", |id| id.as_str());
        format!(
            "{} is served by {runtime}, which does not forward tool calls to the model",
            record.display_name()
        )
    };
    format!(
        "{why}, and {} drives the model through them.\n  Try `hedos ls --capability tools` and pick another, or use aider, which does not need tools.",
        spec.display
    )
}

/// The smallest well-formed tool spec, used only to ask the runtime whether it
/// can accept tools at all.
fn probe_tool() -> JsonValue {
    let mut parameters = BTreeMap::new();
    parameters.insert("type".to_owned(), JsonValue::String("object".to_owned()));
    parameters.insert("properties".to_owned(), JsonValue::Object(BTreeMap::new()));

    let mut tool = BTreeMap::new();
    tool.insert("name".to_owned(), JsonValue::String("noop".to_owned()));
    tool.insert(
        "description".to_owned(),
        JsonValue::String("does nothing".to_owned()),
    );
    tool.insert("parameters".to_owned(), JsonValue::Object(parameters));
    JsonValue::Object(tool)
}

/// Whether a runtime error is about tool support, so the advice can name the
/// real remedy rather than a generic one.
fn mentions_tools(message: &str) -> bool {
    let lowered = message.to_lowercase();
    lowered.contains("tool") || lowered.contains("function calling")
}

/// Spawn the harness with the plan's environment layered over our own, sharing
/// this terminal. A harness is a full-screen TUI, so stdio is inherited rather
/// than captured, and nothing bounds how long it runs.
async fn spawn_harness(
    program: &Path,
    spec: &HarnessSpec,
    plan: &harnesses::LaunchPlan,
    passthrough: &[String],
) -> Result<std::process::ExitStatus, CliError> {
    let mut command = tokio::process::Command::new(program);
    command.args(child_args(passthrough, &plan.args));
    for (key, value) in &plan.env {
        command.env(key, value);
    }
    command.stdin(Stdio::inherit());
    command.stdout(Stdio::inherit());
    command.stderr(Stdio::inherit());

    let mut child = command
        .spawn()
        .map_err(|error| CliError::new(format!("could not start {}: {error}", spec.binary)))?;
    child
        .wait()
        .await
        .map_err(|error| CliError::new(format!("{} failed: {error}", spec.binary)))
}

/// The harness's arguments: the user's own, then the plan's, which land ahead
/// of a `--` the user passed so they are still read as options rather than as
/// the prompt.
fn child_args<'a>(passthrough: &'a [String], planned: &'a [String]) -> Vec<&'a str> {
    let split = passthrough
        .iter()
        .position(|arg| arg == "--")
        .unwrap_or(passthrough.len());
    let (options, rest) = passthrough.split_at(split);
    options
        .iter()
        .chain(planned)
        .chain(rest)
        .map(String::as_str)
        .collect()
}

/// Resolve `arg` to a harness, or let the user pick one when it is absent.
fn choose_harness(out: &Out, arg: Option<&str>) -> Result<&'static HarnessSpec, CliError> {
    if let Some(key) = arg {
        return harnesses::find(key).ok_or_else(|| {
            let known = harnesses::HARNESSES
                .iter()
                .map(|harness| harness.key)
                .collect::<Vec<_>>()
                .join(", ");
            CliError::new(format!(
                "unknown harness \"{key}\" — known harnesses: {known}"
            ))
        });
    }
    if !interactive::is_interactive(out) {
        return Err(CliError::new(
            "no harness given — pass one, or run in a terminal to pick one",
        ));
    }

    // Only offer what is actually installed, so the picker can't lead to a
    // "not found" a moment later.
    let installed: Vec<&HarnessSpec> = harnesses::HARNESSES
        .iter()
        .filter(|harness| kernel::fs::find_on_path(harness.binary).is_some())
        .collect();
    if installed.is_empty() {
        let listing = harnesses::HARNESSES
            .iter()
            .map(|harness| format!("{} · {}", harness.key, harness.homepage))
            .collect::<Vec<_>>()
            .join("\n  ");
        return Err(CliError::new(format!(
            "no supported harness found on PATH — install one of:\n  {listing}"
        )));
    }

    let labels: Vec<String> = installed
        .iter()
        .map(|harness| harness.display.to_owned())
        .collect();
    let index = interactive::select_index("harness", &labels)?;
    installed
        .get(index)
        .copied()
        .ok_or_else(|| CliError::new("nothing selected"))
}

/// The harness's executable, or a user-facing error pointing at its homepage.
fn locate(spec: &HarnessSpec) -> Result<PathBuf, CliError> {
    spec.locate().ok_or_else(|| {
        CliError::new(format!(
            "{} is not installed — `{}` is not on your PATH. See {}",
            spec.display, spec.binary, spec.homepage
        ))
    })
}

/// Write a generated harness config, replacing any previous one.
///
/// These live under the hedos data dir, never beside the user's own config, so
/// launching a harness can't disturb how it behaves when run directly. They
/// carry the gateway's URL and placeholder token, so on Unix the file is
/// created owner-only.
fn write_config(path: &Path, contents: &str) -> Result<(), CliError> {
    write_config_contents(path, contents)
        .map_err(|error| CliError::new(format!("could not write {} — {error}", path.display())))
}

/// The fallible half of [`write_config`], kept separate so its `io::Result`
/// composes cleanly across the Unix/non-Unix branches.
fn write_config_contents(path: &Path, contents: &str) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        file.write_all(contents.as_bytes())
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, contents)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    use kernel::records::{Modality, ModelSource, SourceKind};
    use kernel::routing::RouteRules;

    use super::*;

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    /// A unique temporary directory removed on drop. Built without the
    /// `tempfile` crate to honor the project's minimal-dependency policy.
    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new() -> Self {
            let unique = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or(0);
            let path =
                std::env::temp_dir().join(format!("hedos-launch-test-{pid}-{nanos}-{unique}"));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn a_tight_window_warns_and_a_roomy_or_unknown_one_does_not() {
        use kernel::records::{Modality, ModelSource, RuntimeId, SourceKind};

        let spec = harnesses::find("opencode").expect("opencode spec");

        // A builtin record warns from the kernel's fixed-window policy even
        // when the record itself carries no context length (a shelf that
        // predates the scanner's hint).
        let builtin = ModelRecord::new(
            "Apple Intelligence",
            Modality::text(),
            vec![Capability::chat()],
            ModelSource::new(SourceKind::builtin(), "/System/x"),
        );
        assert_eq!(builtin.context_length, None);
        let note = tight_window_note(&builtin, spec).expect("a warning");
        assert!(note.contains("4096 tokens"));
        assert!(note.contains(spec.display));

        let mut served = ModelRecord::new(
            "small",
            Modality::text(),
            vec![Capability::chat()],
            ModelSource::new(SourceKind::ollama(), "small"),
        );
        served.runtime.id = Some(RuntimeId::ollama());
        assert_eq!(tight_window_note(&served, spec), None);
        served.context_length = Some(COMFORTABLE_WINDOW - 1);
        assert!(tight_window_note(&served, spec).is_some());
        served.context_length = Some(COMFORTABLE_WINDOW);
        assert_eq!(tight_window_note(&served, spec), None);
        // A nonpositive window means unknown everywhere else in the kernel,
        // so it stays quiet here too.
        served.context_length = Some(0);
        assert_eq!(tight_window_note(&served, spec), None);
    }

    #[test]
    #[cfg(unix)]
    fn write_config_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new();
        let path = dir.path.join("config.json");
        write_config(&path, "{}").expect("write config");

        let mode = std::fs::metadata(&path)
            .expect("config file exists")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    #[cfg(unix)]
    fn config_dir_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new();
        let config_dir = dir.path.join("launch");
        create_config_dir(&config_dir).expect("create config dir");

        let mode = std::fs::metadata(&config_dir)
            .expect("config dir exists")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700);
    }

    #[test]
    fn light_work_goes_to_auto_when_either_model_can_drive_the_harness() {
        let record = |capabilities: Vec<Capability>| {
            ModelRecord::new(
                "tiny",
                Modality::text(),
                capabilities,
                ModelSource::new(SourceKind::ollama(), "tiny"),
            )
        };
        let auto = AutoRoute::new(
            "auto",
            "tiny",
            "big",
            RouteRules::default(),
            std::time::Duration::from_secs(60),
        );
        let only = |small: Option<ModelRecord>| ByTier { small, large: None };
        let chats = only(Some(record(vec![Capability::chat()])));
        let calls = only(Some(record(vec![Capability::chat(), Capability::tools()])));
        assert_eq!(
            light_model(&auto, &calls, &Capability::tools()).as_deref(),
            Some("auto")
        );
        assert_eq!(light_model(&auto, &chats, &Capability::tools()), None);
        assert_eq!(
            light_model(&auto, &chats, &Capability::chat()).as_deref(),
            Some("auto")
        );
        assert_eq!(light_model(&auto, &only(None), &Capability::chat()), None);
    }

    #[test]
    fn auto_is_offered_with_what_holds_for_whichever_model_serves() {
        let record = |window: Option<i64>, capabilities: Vec<Capability>| {
            let mut record = ModelRecord::new(
                "m",
                Modality::text(),
                capabilities,
                ModelSource::new(SourceKind::ollama(), "m"),
            );
            record.context_length = window;
            record
        };
        let window = |record: &ModelRecord| record.context_length;
        let auto = AutoRoute::new(
            "auto",
            "tiny",
            "big",
            RouteRules::default(),
            std::time::Duration::from_secs(60),
        );
        let calls = || vec![Capability::chat(), Capability::tools()];
        let seeing = || vec![Capability::chat(), Capability::tools(), Capability::see()];

        let both = ByTier {
            small: Some(record(Some(8_192), seeing())),
            large: Some(record(Some(32_768), calls())),
        };
        let offer = offered_auto(&auto, &both, &Capability::tools(), window).expect("offered");
        assert_eq!(offer.id, "auto");
        assert_eq!(offer.window, Some(8_192));
        assert!(!offer.sees);

        // A tier that cannot serve the harness takes none of its requests.
        let one_serves = ByTier {
            small: Some(record(Some(4_096), vec![Capability::chat()])),
            large: Some(record(Some(32_768), seeing())),
        };
        let offer =
            offered_auto(&auto, &one_serves, &Capability::tools(), window).expect("offered");
        assert_eq!(offer.window, Some(32_768));
        assert!(offer.sees);

        // An unknown window anywhere it could land leaves the whole unknown.
        let unknown = ByTier {
            small: Some(record(None, calls())),
            large: Some(record(Some(32_768), calls())),
        };
        let offer = offered_auto(&auto, &unknown, &Capability::tools(), window).expect("offered");
        assert_eq!(offer.window, None);

        let none = ByTier {
            small: None,
            large: None,
        };
        assert_eq!(
            offered_auto(&auto, &none, &Capability::tools(), window),
            None
        );
    }

    #[test]
    fn a_model_is_offered_under_its_wire_id_with_its_window_and_sight() {
        let mut record = ModelRecord::new(
            "Gemma",
            Modality::text(),
            vec![Capability::chat(), Capability::see()],
            ModelSource::new(SourceKind::ollama(), "gemma3:4b"),
        );
        record.context_length = Some(131_072);
        // The window is the one requests are budgeted against, not the
        // model's declared maximum: a saved context length below it wins.
        let offer = offered(&record, Some(8_192));
        assert_eq!(offer.id, record.wire_id());
        assert_eq!(offer.window, Some(8_192));
        assert!(offer.sees);
    }

    #[test]
    fn plan_arguments_land_ahead_of_a_passthrough_option_terminator() {
        let strings = |args: &[&str]| args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
        let planned = strings(&["--model", "qwen3"]);
        assert_eq!(
            child_args(&strings(&["--print", "--", "-literal prompt"]), &planned),
            vec!["--print", "--model", "qwen3", "--", "-literal prompt"]
        );
        assert_eq!(
            child_args(&strings(&["exec", "hi"]), &planned),
            vec!["exec", "hi", "--model", "qwen3"]
        );
        assert_eq!(child_args(&[], &planned), vec!["--model", "qwen3"]);
    }
}

#[cfg(all(test, unix))]
mod exit_result_tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    fn spec() -> &'static HarnessSpec {
        harnesses::find("aider").expect("aider is registered")
    }

    #[test]
    fn normal_exit_zero_is_ok() {
        let status = std::process::ExitStatus::from_raw(0);
        assert!(exit_result(status, spec()).is_ok());
    }

    #[test]
    fn normal_exit_nonzero_is_an_error_with_the_matching_code() {
        let status = std::process::ExitStatus::from_raw(3 << 8);
        let error = exit_result(status, spec()).expect_err("nonzero exit should error");
        assert_eq!(error.code, 3);
        assert!(error.message.contains("status 3"));
    }

    #[test]
    fn sigint_is_a_quiet_success() {
        let status = std::process::ExitStatus::from_raw(2);
        assert!(exit_result(status, spec()).is_ok());
    }

    #[test]
    fn any_other_signal_exits_with_128_plus_the_signal() {
        let status = std::process::ExitStatus::from_raw(11);
        let error = exit_result(status, spec()).expect_err("sigsegv should error");
        assert_eq!(error.code, 139);
        assert!(error.message.contains("signal 11"));
    }
}
