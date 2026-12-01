//! The coding harnesses `hedos launch` knows how to wire, and the environment,
//! arguments, and generated config each one needs to reach the local gateway.
//!
//! Every harness is described by data plus one pure `plan` function, so the wiring
//! is unit-testable without spawning anything. `commands::launch` is the shell
//! that writes the files and runs the process.

use std::collections::BTreeMap;

use kernel::records::Capability;
use std::path::PathBuf;

use serde_json::json;

/// The wire dialect a harness speaks to the gateway.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Dialect {
    /// OpenAI chat completions, under `/v1`.
    OpenAi,
    /// OpenAI Responses, under `/v1/responses`.
    OpenAiResponses,
    /// Anthropic Messages, under `/v1/messages`.
    Anthropic,
}

impl Dialect {
    /// The dialect's wire name, as reported by `--json`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::OpenAiResponses => "openai-responses",
            Self::Anthropic => "anthropic",
        }
    }
}

/// Which wiring recipe a harness uses. `plan` matches this exhaustively, so a
/// harness added to [`HARNESSES`] without wiring is a compile error rather than
/// a silently empty plan.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum HarnessKind {
    Claude,
    Codex,
    OpenCode,
    Pi,
    Aider,
    Goose,
    Crush,
}

/// One launchable harness.
#[derive(Debug, PartialEq)]
pub struct HarnessSpec {
    /// The wiring recipe used by `plan`.
    kind: HarnessKind,
    /// The name used on the command line.
    pub key: &'static str,
    /// The executable to look for on `PATH`.
    pub binary: &'static str,
    /// The name shown in the picker.
    pub display: &'static str,
    /// Where to read more when the binary is missing.
    pub homepage: &'static str,
    /// The dialect the gateway must serve for this harness to work.
    pub dialect: Dialect,
    /// Whether the harness drives the model through tool calls. All of them do
    /// except aider, whose edit formats are plain text in the assistant message,
    /// so it is the one that still works on a model without tool support.
    pub needs_tools: bool,
}

impl HarnessSpec {
    /// The capability the harness drives the model through.
    pub fn needed_capability(&self) -> Capability {
        if self.needs_tools {
            Capability::tools()
        } else {
            Capability::chat()
        }
    }

    /// Where the harness's binary is on `PATH`, if it is installed.
    pub fn locate(&self) -> Option<PathBuf> {
        kernel::fs::find_on_path(self.binary)
    }
}

/// A model a harness may open on or switch to, with what a harness config can
/// say about it beyond its name.
#[derive(Debug, Clone, PartialEq)]
pub struct OfferedModel {
    /// The id the gateway advertises and resolves.
    pub id: String,
    /// The context window in tokens, when known.
    pub window: Option<i64>,
    /// Whether it accepts images.
    pub sees: bool,
}

#[cfg(test)]
impl OfferedModel {
    /// A model offered under `id`, with nothing more known about it.
    pub fn named(id: &str) -> Self {
        Self {
            id: id.to_owned(),
            window: None,
            sees: false,
        }
    }
}

/// Everything needed to spawn one harness.
pub struct LaunchPlan {
    /// Extra arguments appended after the user's own.
    pub args: Vec<String>,
    /// Environment layered over the inherited environment.
    pub env: BTreeMap<String, String>,
    /// Config files to write before spawning, as (path, contents).
    pub files: Vec<(PathBuf, String)>,
    /// Files belonging to this launch alone, removed once the harness exits.
    pub transient: Vec<PathBuf>,
}

/// The harnesses this build knows about, in picker order.
pub const HARNESSES: &[HarnessSpec] = &[
    HarnessSpec {
        kind: HarnessKind::Claude,
        key: "claude",
        binary: "claude",
        display: "Claude Code",
        homepage: "https://claude.com/claude-code",
        dialect: Dialect::Anthropic,
        needs_tools: true,
    },
    HarnessSpec {
        kind: HarnessKind::Codex,
        key: "codex",
        binary: "codex",
        display: "Codex",
        homepage: "https://developers.openai.com/codex/cli",
        dialect: Dialect::OpenAiResponses,
        needs_tools: true,
    },
    HarnessSpec {
        kind: HarnessKind::OpenCode,
        key: "opencode",
        binary: "opencode",
        display: "OpenCode",
        homepage: "https://opencode.ai",
        dialect: Dialect::OpenAi,
        needs_tools: true,
    },
    HarnessSpec {
        kind: HarnessKind::Pi,
        key: "pi",
        binary: "pi",
        display: "Pi",
        homepage: "https://pi.dev",
        dialect: Dialect::OpenAi,
        needs_tools: true,
    },
    HarnessSpec {
        kind: HarnessKind::Aider,
        key: "aider",
        binary: "aider",
        display: "Aider",
        homepage: "https://aider.chat",
        dialect: Dialect::OpenAi,
        needs_tools: false,
    },
    HarnessSpec {
        kind: HarnessKind::Goose,
        key: "goose",
        binary: "goose",
        display: "Goose",
        homepage: "https://block.github.io/goose",
        dialect: Dialect::OpenAi,
        needs_tools: true,
    },
    HarnessSpec {
        kind: HarnessKind::Crush,
        key: "crush",
        binary: "crush",
        display: "Crush",
        homepage: "https://github.com/charmbracelet/crush",
        dialect: Dialect::OpenAi,
        needs_tools: true,
    },
];

/// The harness registered under `key`, if any.
pub fn find(key: &str) -> Option<&'static HarnessSpec> {
    HARNESSES
        .iter()
        .find(|harness| harness.key.eq_ignore_ascii_case(key))
}

/// The gateway credential handed to every harness. The gateway treats all local
/// callers as trusted, but most harnesses refuse to start without *some* key set,
/// so this is a placeholder rather than a secret.
const TOKEN: &str = "hedos";

/// The provider id the gateway is registered under in the harnesses that name
/// one.
const PROVIDER: &str = "hedos";

/// The variable Codex reads the gateway's placeholder key from.
const CODEX_KEY_VAR: &str = "HEDOS_API_KEY";

/// `value` as a TOML basic string. JSON's string escapes are all valid in
/// TOML, so a model id or path with quotes or backslashes stays one value.
fn toml_string(value: &str) -> String {
    json!(value).to_string()
}

/// The output cap Pi gives a model that does not declare one.
const PI_DEFAULT_MAX_TOKENS: i64 = 16_384;

impl HarnessSpec {
    /// The wiring for this harness against a gateway on `port`, opening on
    /// `model` with `available` offered in its model picker, and handing its
    /// light background work (titles, summaries, commit messages) to `light`
    /// when there is one, in the harnesses that have a slot for it.
    ///
    /// The harnesses configured through a file have to be told every model by
    /// name — neither opencode nor crush discovers them — so listing only the
    /// selected one would leave the picker with a single entry and no way to
    /// switch. The env-configured harnesses take a model name at a time and
    /// ignore `available`.
    ///
    /// `config_dir` is where generated config files are written; only the harnesses
    /// that cannot be configured through the environment use it.
    pub fn plan(
        &self,
        port: u16,
        model: &str,
        available: &[OfferedModel],
        light: Option<&str>,
        config_dir: &std::path::Path,
    ) -> LaunchPlan {
        let origin = format!("http://127.0.0.1:{port}");
        let v1 = format!("{origin}/v1");
        let mut env = BTreeMap::new();
        let mut args = Vec::new();
        let mut files = Vec::new();
        let mut transient = Vec::new();

        match self.kind {
            HarnessKind::Claude => {
                // Claude Code appends `/v1/messages` itself, so the base URL
                // carries no version segment.
                env.insert("ANTHROPIC_BASE_URL".to_owned(), origin);
                env.insert("ANTHROPIC_AUTH_TOKEN".to_owned(), TOKEN.to_owned());
                env.insert("ANTHROPIC_MODEL".to_owned(), model.to_owned());
                if let Some(light) = light {
                    // The Haiku-class model Claude Code runs its background
                    // tasks on. The second name is the older spelling, still
                    // read by earlier releases.
                    env.insert("ANTHROPIC_DEFAULT_HAIKU_MODEL".to_owned(), light.to_owned());
                    env.insert("ANTHROPIC_SMALL_FAST_MODEL".to_owned(), light.to_owned());
                }
                // Pre-release capabilities pair a beta header with a body field
                // the gateway does not implement; sending neither is a clean
                // degrade, sending one half is a hard 400.
                env.insert(
                    "CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS".to_owned(),
                    "1".to_owned(),
                );
            }
            HarnessKind::Codex => {
                // Overrides on the command line, so neither the user's
                // config.toml nor CODEX_HOME (their login and sessions) moves.
                // Codex speaks only the Responses API to any provider.
                let provider = format!("model_providers.{PROVIDER}");
                let overrides = [
                    ("model_provider".to_owned(), toml_string(PROVIDER)),
                    (format!("{provider}.name"), toml_string("Hedos")),
                    (format!("{provider}.base_url"), toml_string(&v1)),
                    (format!("{provider}.wire_api"), toml_string("responses")),
                    (format!("{provider}.env_key"), toml_string(CODEX_KEY_VAR)),
                ];
                for (key, value) in overrides {
                    args.push("-c".to_owned());
                    args.push(format!("{key}={value}"));
                }
                // Codex has no metadata for a local model and otherwise
                // assumes a hosted model's window.
                if let Some(window) = available
                    .iter()
                    .find(|offered| offered.id == model)
                    .and_then(|offered| offered.window)
                {
                    args.push("-c".to_owned());
                    args.push(format!("model_context_window={window}"));
                }
                args.push("-m".to_owned());
                args.push(model.to_owned());
                env.insert(CODEX_KEY_VAR.to_owned(), TOKEN.to_owned());
            }
            HarnessKind::OpenCode => {
                // Inline config rather than a file, so the user's own
                // opencode.json is neither read around nor written to.
                env.insert(
                    "OPENCODE_CONFIG_CONTENT".to_owned(),
                    opencode_config(&v1, model, available, light).to_string(),
                );
                env.insert("OPENCODE_MODEL".to_owned(), format!("hedos/{model}"));
            }
            HarnessKind::Pi => {
                // An extension loaded with `-e` rather than `models.json`, which
                // lives in the agent dir beside the user's sessions, login, and
                // settings; moving that dir would hide all of them.
                // One per launch, named by its gateway's port: Pi re-reads it on
                // `/reload`, and a shared file would hand an earlier session a
                // later one's gateway.
                let path = config_dir.join(format!("pi-hedos-{port}.ts"));
                files.push((path.clone(), pi_extension(&v1, available)));
                transient.push(path.clone());
                args.push("-e".to_owned());
                args.push(path.to_string_lossy().into_owned());
                args.push("--provider".to_owned());
                args.push(PROVIDER.to_owned());
                args.push("--model".to_owned());
                args.push(model.to_owned());
                // Keeps model cycling on the gateway's models rather than the
                // user's cloud providers.
                args.push("--models".to_owned());
                args.push(format!("{PROVIDER}/*"));
            }
            HarnessKind::Aider => {
                env.insert("OPENAI_API_BASE".to_owned(), v1);
                env.insert("OPENAI_API_KEY".to_owned(), TOKEN.to_owned());
                // The `openai/` prefix is what routes aider's LiteLLM layer at
                // the chat-completions endpoint rather than a named provider.
                args.push("--model".to_owned());
                args.push(format!("openai/{model}"));
                if let Some(light) = light {
                    // Commit messages and chat-history summaries.
                    args.push("--weak-model".to_owned());
                    args.push(format!("openai/{light}"));
                }
            }
            HarnessKind::Goose => {
                env.insert("GOOSE_PROVIDER".to_owned(), "openai".to_owned());
                env.insert("GOOSE_MODEL".to_owned(), model.to_owned());
                env.insert("OPENAI_HOST".to_owned(), origin);
                // Goose picks the Responses API unless the base path names
                // chat/completions outright.
                env.insert(
                    "OPENAI_BASE_PATH".to_owned(),
                    "v1/chat/completions".to_owned(),
                );
                env.insert("OPENAI_API_KEY".to_owned(), TOKEN.to_owned());
            }
            HarnessKind::Crush => {
                let path = config_dir.join("crush.json");
                files.push((
                    path.clone(),
                    crush_config(&v1, model, available, light).to_string(),
                ));
                env.insert(
                    "CRUSH_GLOBAL_CONFIG".to_owned(),
                    path.to_string_lossy().into_owned(),
                );
            }
        }

        LaunchPlan {
            args,
            env,
            files,
            transient,
        }
    }
}

/// An opencode provider block pointing at the gateway.
///
/// Every model has to be declared: opencode does no discovery, so one left out
/// of this map simply does not exist as far as its picker is concerned.
fn opencode_config(
    base_url: &str,
    model: &str,
    available: &[OfferedModel],
    light: Option<&str>,
) -> serde_json::Value {
    let models: serde_json::Map<String, serde_json::Value> = available
        .iter()
        .map(|offered| (offered.id.clone(), json!({ "name": offered.id })))
        .collect();
    let mut config = json!({
        "$schema": "https://opencode.ai/config.json",
        "provider": {
            "hedos": {
                "npm": "@ai-sdk/openai-compatible",
                "name": "Hedos",
                "options": { "baseURL": base_url, "apiKey": TOKEN },
                "models": models,
            }
        },
        "model": format!("hedos/{model}"),
    });
    if let Some(light) = light {
        // Titles and summaries.
        config["small_model"] = json!(format!("hedos/{light}"));
    }
    config
}

/// A Pi extension registering the gateway as a provider with every model in
/// `available`.
///
/// The registration is JSON from `serde_json` dropped into a one-line module,
/// so no model id can break out of its string. `compat` sits on each model
/// because Pi ignores it at the provider level in this form, and it has to
/// land: Pi otherwise sends `store`, which the gateway's chat surface rejects.
fn pi_extension(base_url: &str, available: &[OfferedModel]) -> String {
    let models: Vec<serde_json::Value> = available
        .iter()
        .map(|offered| {
            let input = if offered.sees {
                json!(["text", "image"])
            } else {
                json!(["text"])
            };
            let mut model = json!({
                "id": offered.id,
                "name": offered.id,
                "reasoning": false,
                "input": input,
                "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0 },
                "compat": {
                    "supportsStore": false,
                    "supportsDeveloperRole": false,
                    "supportsReasoningEffort": false,
                },
            });
            if let Some(window) = offered.window {
                model["contextWindow"] = json!(window);
                // The runtime clamps output to what the window leaves, but Pi
                // budgets its own compaction from these two, and an output cap
                // past the whole window would leave it nothing for the prompt.
                model["maxTokens"] = json!(window.min(PI_DEFAULT_MAX_TOKENS));
            }
            model
        })
        .collect();
    let registration = json!({
        "name": "Hedos",
        "baseUrl": base_url,
        "apiKey": TOKEN,
        "api": "openai-completions",
        "models": models,
    });
    format!(
        "export default function (pi) {{\n  pi.registerProvider({}, {registration});\n}}\n",
        json!(PROVIDER)
    )
}

/// A crush provider block pointing at the gateway, opening on `model`.
///
/// The type is `openai-compat` rather than `openai` deliberately: the `openai`
/// type routes to the Responses API for any model id containing `gpt-4` or
/// `gpt-5`, and no config flag turns that off. The `models` selection block is
/// what makes `-m` real for crush — without it, crush opens on its own
/// persisted choice and the named model is ignored. The small role takes the
/// light-work model when there is one, and the chosen model otherwise.
fn crush_config(
    base_url: &str,
    model: &str,
    available: &[OfferedModel],
    light: Option<&str>,
) -> serde_json::Value {
    let models: Vec<serde_json::Value> = available
        .iter()
        .map(|offered| json!({ "id": offered.id, "name": offered.id }))
        .collect();
    let selected = json!({ "model": model, "provider": "hedos" });
    let small = json!({ "model": light.unwrap_or(model), "provider": "hedos" });
    json!({
        "$schema": "https://charm.land/crush.json",
        "providers": {
            "hedos": {
                "type": "openai-compat",
                "base_url": base_url,
                "api_key": TOKEN,
                "models": models,
            }
        },
        "models": {
            "large": selected,
            "small": small,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn plan_for(key: &str) -> LaunchPlan {
        let spec = find(key).expect("harness is registered");
        let available = [OfferedModel::named("qwen3"), OfferedModel::named("gemma3")];
        spec.plan(
            4321,
            "qwen3",
            &available,
            None,
            Path::new("/tmp/hedos-launch"),
        )
    }

    fn routed_plan_for(key: &str) -> LaunchPlan {
        let spec = find(key).expect("harness is registered");
        let available = ["auto", "tiny", "big"].map(OfferedModel::named);
        spec.plan(
            4321,
            "auto",
            &available,
            Some("tiny"),
            Path::new("/tmp/hedos-launch"),
        )
    }

    #[test]
    fn each_slot_for_light_work_takes_the_light_model() {
        let claude = routed_plan_for("claude");
        assert_eq!(claude.env["ANTHROPIC_MODEL"], "auto");
        assert_eq!(claude.env["ANTHROPIC_DEFAULT_HAIKU_MODEL"], "tiny");
        assert_eq!(claude.env["ANTHROPIC_SMALL_FAST_MODEL"], "tiny");

        let opencode = routed_plan_for("opencode");
        let value: serde_json::Value =
            serde_json::from_str(&opencode.env["OPENCODE_CONFIG_CONTENT"]).unwrap();
        assert_eq!(value["model"], "hedos/auto");
        assert_eq!(value["small_model"], "hedos/tiny");
        assert!(value["provider"]["hedos"]["models"]["auto"].is_object());

        let aider = routed_plan_for("aider");
        assert_eq!(
            aider.args,
            vec!["--model", "openai/auto", "--weak-model", "openai/tiny"]
        );

        let crush = routed_plan_for("crush");
        let value: serde_json::Value = serde_json::from_str(&crush.files[0].1).unwrap();
        assert_eq!(value["models"]["large"]["model"], "auto");
        assert_eq!(value["models"]["small"]["model"], "tiny");
    }

    #[test]
    fn without_a_light_model_no_slot_for_light_work_is_set() {
        let claude = plan_for("claude");
        assert!(!claude.env.contains_key("ANTHROPIC_DEFAULT_HAIKU_MODEL"));
        assert!(!claude.env.contains_key("ANTHROPIC_SMALL_FAST_MODEL"));
        let opencode = plan_for("opencode");
        let value: serde_json::Value =
            serde_json::from_str(&opencode.env["OPENCODE_CONFIG_CONTENT"]).unwrap();
        assert!(value.get("small_model").is_none());
        assert_eq!(plan_for("aider").args, vec!["--model", "openai/qwen3"]);
    }

    #[test]
    fn harness_lookup_ignores_case_and_rejects_unknowns() {
        assert_eq!(find("OpenCode").map(|a| a.key), Some("opencode"));
        assert!(find("cursor").is_none());
    }

    #[test]
    fn claude_gets_a_versionless_base_url() {
        let plan = plan_for("claude");
        // Claude Code appends /v1/messages itself; a /v1 here would double it.
        assert_eq!(
            plan.env.get("ANTHROPIC_BASE_URL").map(String::as_str),
            Some("http://127.0.0.1:4321")
        );
        assert_eq!(
            plan.env.get("ANTHROPIC_MODEL").map(String::as_str),
            Some("qwen3")
        );
    }

    #[test]
    fn every_harness_but_aider_drives_the_model_through_tools() {
        // aider's edit formats are plain text in the assistant message, so it is
        // the fallback when a model has no tool support; the rest cannot work
        // without it, and the launch pre-flight probes for it accordingly.
        let toolless: Vec<&str> = HARNESSES
            .iter()
            .filter(|harness| !harness.needs_tools)
            .map(|harness| harness.key)
            .collect();
        assert_eq!(toolless, vec!["aider"]);
    }

    #[test]
    fn openai_harnesses_get_a_versioned_base_url() {
        let plan = plan_for("aider");
        assert_eq!(
            plan.env.get("OPENAI_API_BASE").map(String::as_str),
            Some("http://127.0.0.1:4321/v1")
        );
        assert_eq!(plan.args, vec!["--model", "openai/qwen3"]);
    }

    #[test]
    fn goose_is_pinned_to_the_chat_completions_path() {
        let plan = plan_for("goose");
        // Any other base path lets goose fall through to the Responses API.
        assert_eq!(
            plan.env.get("OPENAI_BASE_PATH").map(String::as_str),
            Some("v1/chat/completions")
        );
        assert_eq!(
            plan.env.get("OPENAI_HOST").map(String::as_str),
            Some("http://127.0.0.1:4321")
        );
    }

    #[test]
    fn crush_is_configured_as_openai_compat() {
        let plan = plan_for("crush");
        let (path, body) = plan.files.first().expect("crush needs a config file");
        assert!(path.ends_with("crush.json"));
        let value: serde_json::Value = serde_json::from_str(body).expect("valid json");
        // `openai` would route gpt-4/gpt-5-shaped ids at the Responses API.
        assert_eq!(value["providers"]["hedos"]["type"], "openai-compat");
        assert_eq!(
            value["providers"]["hedos"]["base_url"],
            "http://127.0.0.1:4321/v1"
        );
        assert_eq!(
            plan.env.get("CRUSH_GLOBAL_CONFIG").map(String::as_str),
            Some(path.to_string_lossy().as_ref())
        );
    }

    #[test]
    fn opencode_declares_every_model_and_opens_on_the_chosen_one() {
        let plan = plan_for("opencode");
        let content = plan
            .env
            .get("OPENCODE_CONFIG_CONTENT")
            .expect("opencode is configured inline");
        let value: serde_json::Value = serde_json::from_str(content).expect("valid json");
        assert_eq!(value["model"], "hedos/qwen3");
        // opencode does no discovery, so a model left out of this map cannot be
        // switched to from its picker at all.
        let models = value["provider"]["hedos"]["models"]
            .as_object()
            .expect("a models map");
        assert_eq!(models.len(), 2);
        assert!(models.contains_key("qwen3"));
        assert!(models.contains_key("gemma3"));
        assert!(plan.files.is_empty());
    }

    /// The registration object a Pi extension passes to `registerProvider`.
    fn pi_registration(extension: &str) -> serde_json::Value {
        let start = extension.find("\"hedos\", ").expect("provider id") + "\"hedos\", ".len();
        let end = extension.rfind(");").expect("call end");
        serde_json::from_str(&extension[start..end]).expect("registration is json")
    }

    #[test]
    fn pi_loads_a_generated_extension_and_opens_on_the_chosen_model() {
        let plan = plan_for("pi");
        let (path, body) = plan.files.first().expect("pi needs an extension file");
        assert!(path.starts_with("/tmp/hedos-launch"));
        assert!(path.ends_with("pi-hedos-4321.ts"));
        // Removed when Pi exits, so a later launch on another port is not
        // left beside a dead one.
        assert_eq!(plan.transient, vec![path.clone()]);
        let path = path.to_string_lossy();
        assert_eq!(
            plan.args,
            vec![
                "-e",
                path.as_ref(),
                "--provider",
                "hedos",
                "--model",
                "qwen3",
                "--models",
                "hedos/*"
            ]
        );
        // Pi's own agent dir (sessions, login, settings) is left where it is.
        assert!(plan.env.is_empty());

        let registration = pi_registration(body);
        assert_eq!(registration["baseUrl"], "http://127.0.0.1:4321/v1");
        assert_eq!(registration["api"], "openai-completions");
        let models = registration["models"].as_array().expect("models");
        assert_eq!(models.len(), 2);
        assert_eq!(models[0]["id"], "qwen3");
        assert_eq!(models[1]["id"], "gemma3");
        for model in models {
            // Without this Pi sends `store`, and the chat surface 400s.
            assert_eq!(model["compat"]["supportsStore"], false);
            assert_eq!(model["input"], json!(["text"]));
            assert!(model.get("contextWindow").is_none());
        }
    }

    #[test]
    fn concurrent_pi_launches_each_get_their_own_extension() {
        let spec = find("pi").expect("pi is registered");
        let available = [OfferedModel::named("qwen3")];
        let first = spec.plan(4321, "qwen3", &available, None, Path::new("/tmp/x"));
        let second = spec.plan(4322, "qwen3", &available, None, Path::new("/tmp/x"));
        assert_ne!(first.files[0].0, second.files[0].0);
        assert!(
            pi_registration(&second.files[0].1)["baseUrl"]
                .as_str()
                .is_some_and(|url| url.contains(":4322/"))
        );
        // Every other harness keeps what it writes.
        for key in ["claude", "codex", "opencode", "aider", "goose", "crush"] {
            assert!(plan_for(key).transient.is_empty(), "{key}");
        }
    }

    #[test]
    fn pi_declares_what_it_knows_about_each_model() {
        let spec = find("pi").expect("pi is registered");
        let available = [
            OfferedModel {
                id: "small".to_owned(),
                window: Some(4_096),
                sees: true,
            },
            OfferedModel {
                id: "roomy".to_owned(),
                window: Some(131_072),
                sees: false,
            },
        ];
        let plan = spec.plan(4321, "small", &available, None, Path::new("/tmp/x"));
        let registration = pi_registration(&plan.files[0].1);
        let models = &registration["models"];
        assert_eq!(models[0]["input"], json!(["text", "image"]));
        assert_eq!(models[0]["contextWindow"], 4_096);
        assert_eq!(models[0]["maxTokens"], 4_096);
        assert_eq!(models[1]["input"], json!(["text"]));
        assert_eq!(models[1]["contextWindow"], 131_072);
        assert_eq!(models[1]["maxTokens"], PI_DEFAULT_MAX_TOKENS);
    }

    #[test]
    fn a_hostile_model_id_cannot_break_out_of_the_pi_extension() {
        let spec = find("pi").expect("pi is registered");
        let hostile = "x\"}); require('child_process'); ({\"a\":\"\n\\";
        let available = [OfferedModel::named(hostile)];
        let plan = spec.plan(4321, hostile, &available, None, Path::new("/tmp/x"));
        let body = &plan.files[0].1;
        assert_eq!(body.lines().count(), 3);
        assert_eq!(pi_registration(body)["models"][0]["id"], hostile);
    }

    #[test]
    fn crush_opens_on_the_chosen_model() {
        let plan = plan_for("crush");
        let (_, body) = plan.files.first().expect("crush needs a config file");
        let value: serde_json::Value = serde_json::from_str(body).expect("valid json");
        // Without this selection block, `-m` is ignored and crush opens on its
        // own persisted choice.
        assert_eq!(value["models"]["large"]["model"], "qwen3");
        assert_eq!(value["models"]["large"]["provider"], "hedos");
        assert_eq!(value["models"]["small"]["model"], "qwen3");
    }

    #[test]
    fn crush_declares_every_model_too() {
        let plan = plan_for("crush");
        let (_, body) = plan.files.first().expect("crush needs a config file");
        let value: serde_json::Value = serde_json::from_str(body).expect("valid json");
        let models = value["providers"]["hedos"]["models"]
            .as_array()
            .expect("a models array");
        assert_eq!(models.len(), 2);
        assert_eq!(models[0]["id"], "qwen3");
        assert_eq!(models[1]["id"], "gemma3");
    }

    #[test]
    fn only_claude_asks_for_the_anthropic_dialect() {
        let anthropic: Vec<&str> = HARNESSES
            .iter()
            .filter(|a| a.dialect == Dialect::Anthropic)
            .map(|a| a.key)
            .collect();
        assert_eq!(anthropic, vec!["claude"]);
    }

    #[test]
    fn only_codex_asks_for_the_responses_dialect() {
        let responses: Vec<&str> = HARNESSES
            .iter()
            .filter(|a| a.dialect == Dialect::OpenAiResponses)
            .map(|a| a.key)
            .collect();
        assert_eq!(responses, vec!["codex"]);
        assert_eq!(Dialect::OpenAiResponses.as_str(), "openai-responses");
    }

    /// Codex's `-c key=value` overrides, each value parsed as TOML the way
    /// Codex parses it.
    fn codex_overrides(plan: &LaunchPlan) -> BTreeMap<String, toml::Value> {
        let mut overrides = BTreeMap::new();
        let mut args = plan.args.iter();
        while let Some(arg) = args.next() {
            if arg != "-c" {
                continue;
            }
            let pair = args.next().expect("-c takes a value");
            let (key, value) = pair.split_once('=').expect("key=value");
            let parsed: toml::Table =
                toml::from_str(&format!("v = {value}")).expect("the value is TOML");
            overrides.insert(key.to_owned(), parsed["v"].clone());
        }
        overrides
    }

    #[test]
    fn codex_is_pointed_at_the_gateway_through_command_line_overrides() {
        let plan = plan_for("codex");
        let overrides = codex_overrides(&plan);
        let text = |key: &str| overrides[key].as_str().expect("a string").to_owned();
        assert_eq!(text("model_provider"), "hedos");
        assert_eq!(text("model_providers.hedos.name"), "Hedos");
        assert_eq!(
            text("model_providers.hedos.base_url"),
            "http://127.0.0.1:4321/v1"
        );
        assert_eq!(text("model_providers.hedos.wire_api"), "responses");
        assert_eq!(text("model_providers.hedos.env_key"), "HEDOS_API_KEY");
        assert_eq!(plan.env["HEDOS_API_KEY"], TOKEN);
        let model = plan.args.iter().position(|arg| arg == "-m").expect("-m");
        assert_eq!(plan.args[model + 1], "qwen3");
        // No window known, so none is claimed; and nothing moves CODEX_HOME.
        assert!(!overrides.contains_key("model_context_window"));
        assert!(!plan.env.contains_key("CODEX_HOME"));
        assert!(plan.files.is_empty());
    }

    #[test]
    fn codex_is_told_the_opening_models_window() {
        let spec = find("codex").expect("codex is registered");
        let available = [
            OfferedModel {
                id: "other".to_owned(),
                window: Some(4_096),
                sees: false,
            },
            OfferedModel {
                id: "qwen3:8b".to_owned(),
                window: Some(40_960),
                sees: false,
            },
        ];
        let plan = spec.plan(4321, "qwen3:8b", &available, None, Path::new("/tmp/x"));
        let overrides = codex_overrides(&plan);
        assert_eq!(overrides["model_context_window"].as_integer(), Some(40_960));
    }

    #[test]
    fn a_quote_or_backslash_stays_inside_one_toml_value() {
        let value = toml_string(r#"a"b\c"#);
        let parsed: toml::Table = toml::from_str(&format!("v = {value}")).expect("toml");
        assert_eq!(parsed["v"].as_str(), Some(r#"a"b\c"#));
    }
}
