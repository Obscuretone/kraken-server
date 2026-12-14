use super::*;
use std::net::{Ipv4Addr, SocketAddr, TcpListener};

pub(super) const PROVIDER: &str = "kraken_ollama";
pub(super) const UNAVAILABLE: &str = "Kraken couldn’t verify the local Ollama route. Your draft is still here.";
const MODEL_PREFIX: &str = "ollama/";
const MAC_NETWORK_PROFILE: &str =
    "(version 1) (allow default) (deny network-outbound) (allow network-outbound (remote ip \"localhost:*\"))";

pub(super) fn model_name(id: &str) -> Option<&str> {
    id.strip_prefix(MODEL_PREFIX).filter(|name| {
        !name.is_empty() && name.len() <= 112
            && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"-._:/".contains(&byte))
    })
}

pub fn is_local_ollama_model(id: &str) -> bool {
    id.starts_with(MODEL_PREFIX)
}

pub(super) enum CatalogTarget {
    Desktop(Vec<ModelChoice>),
    Owner(Sender<Result<LocalOllamaCatalog, NativeSendError>>),
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Binding {
    pub workspace: PathBuf,
    pub model: String,
}

impl Binding {
    pub(super) fn model_id(&self) -> String {
        format!("{MODEL_PREFIX}{}", self.model)
    }

    pub(super) fn apply(&self, params: &mut Value) {
        params["modelProvider"] = json!(PROVIDER);
        params["model"] = json!(self.model);
        params["cwd"] = json!(self.workspace);
        params["config"] = json!({"web_search":"disabled"});
    }

    pub(super) fn apply_to_start(&self, params: &mut Value) {
        self.apply(params);
        params["allowProviderModelFallback"] = json!(false);
        params["ephemeral"] = json!(false);
    }

    pub(super) fn confirms(&self, result: &Value, thread: &str) -> bool {
        codex_provider_matches(result, PROVIDER)
            && result["model"].as_str() == Some(self.model.as_str())
            && result["thread"]["id"].as_str() == Some(thread)
            && result["thread"]["ephemeral"] == false
            && result["thread"]["cwd"].as_str().is_some_and(|cwd| native_workspace_matches(Path::new(cwd), &self.workspace))
            && result["cwd"].as_str().is_none_or(|cwd| native_workspace_matches(Path::new(cwd), &self.workspace))
    }
}

pub(super) struct Runtime {
    child: Child,
    address: SocketAddr,
}

impl Runtime {
    pub(super) fn discover() -> Option<Self> {
        if !cfg!(target_os = "macos") {
            return None;
        }
        let store = std::env::var_os("OLLAMA_MODELS").filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|base| PathBuf::from(base).join(".ollama/models")))?;
        if !store.is_absolute() || std::fs::read_dir(store.join("manifests")).ok()?.next().is_none() {
            return None;
        }
        let binary = ["/Applications/Ollama.app/Contents/Resources/ollama", "/opt/homebrew/bin/ollama", "/usr/local/bin/ollama"]
            .into_iter().map(Path::new).find(|path| crate::providers::is_executable(path))?;
        Self::launch(binary, &store).ok()
    }

    fn launch(binary: &Path, store: &Path) -> io::Result<Self> {
        let address = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?.local_addr()?;
        let child = std::process::Command::new("/usr/bin/sandbox-exec")
            .args(["-p", MAC_NETWORK_PROFILE]).arg(binary).arg("serve")
            .env("OLLAMA_HOST", address.to_string())
            .env("OLLAMA_MODELS", store)
            .env("OLLAMA_NO_CLOUD", "1")
            .env("OLLAMA_NOPRUNE", "1")
            .env("OLLAMA_KEEP_ALIVE", "0")
            .process_group(0)
            .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped())
            .spawn()?;
        let mut runtime = Self { child, address };
        let stderr = runtime.child.stderr.take().expect("owned Ollama stderr");
        let (ready, signals) = mpsc::sync_channel(1);
        let listening = format!("msg=\"Listening on {address} (version ");
        thread::Builder::new().name("kraken-ollama-readiness".into()).spawn(move || {
            let mut local_only = false;
            let mut bound = false;
            let mut ready = Some(ready);
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                if ready.is_some() {
                    local_only |= line.ends_with("msg=\"Ollama cloud disabled: true\"");
                    bound |= line.contains(&listening);
                    if local_only && bound && let Some(ready) = ready.take() {
                        let _ = ready.send(());
                    }
                }
            }
        })?;
        signals.recv_timeout(Duration::from_secs(4))
            .map_err(|_| io::Error::other("Couldn't verify the local Ollama process."))?;
        if runtime.alive() { Ok(runtime) } else { Err(io::Error::other("Local Ollama stopped.")) }
    }

    pub(super) fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn base_url(&self) -> String {
        format!("http://{}/v1", self.address)
    }

    pub(super) fn configure_codex(&self, command: &mut std::process::Command) {
        // Bypass a configured proxy for the owned listener while preserving other exclusions.
        let mut exclusions = std::env::var("NO_PROXY").or_else(|_| std::env::var("no_proxy")).unwrap_or_default();
        if !exclusions.is_empty() {
            exclusions.push(',');
        }
        exclusions.push_str("127.0.0.1");
        let base = self.base_url();
        let config = format!(
            "model_providers.{PROVIDER}={{name=\"Local Ollama\",base_url=\"{base}\",wire_api=\"responses\",requires_openai_auth=false,supports_websockets=false,request_max_retries=0,stream_max_retries=0}}"
        );
        command.env("NO_PROXY", &exclusions).env("no_proxy", &exclusions)
            .arg("-c").arg(config);
    }

    pub(super) fn matches_provider(&self, response: &Value) -> bool {
        provider_at(response, &self.base_url())
    }

    pub(super) fn matches_workspace_config(&self, response: &Value) -> bool {
        let provider = &response["config"]["model_providers"][PROVIDER];
        provider["base_url"] == self.base_url() && provider["wire_api"] == "responses"
            && provider["requires_openai_auth"] == false && provider["supports_websockets"] == false
    }

    pub(super) fn models(&mut self) -> Vec<ModelChoice> {
        let Some(tags) = self.api("/api/tags", None) else { return Vec::new() };
        let deadline = Instant::now() + Duration::from_millis(650);
        tags["models"].as_array().into_iter().flatten()
            .filter_map(installed_name)
            .take(16)
            .take_while(|_| Instant::now() < deadline)
            .filter(|name| self.supports_tools(name))
            .map(|name| ModelChoice {
                id: format!("{MODEL_PREFIX}{name}"),
                name: format!("Local Ollama · {name}"),
                efforts: Vec::new(),
                service_tiers: Vec::new(),
            })
            .collect()
    }

    pub(super) fn supports_tools(&mut self, name: &str) -> bool {
        self.api("/api/show", Some(json!({"model":name})))
            .is_some_and(|show| tool_model(&show))
    }

    fn api(&mut self, path: &str, body: Option<Value>) -> Option<Value> {
        if !self.alive() {
            return None;
        }
        let mut request = std::process::Command::new("/usr/bin/curl");
        request.args(["-q", "--fail", "--silent", "--noproxy", "*", "--connect-timeout", "0.5",
                      "--max-time", "1", "--max-filesize", "1048576"]);
        if let Some(body) = body {
            request.args(["--header", "Content-Type: application/json", "--data-binary"]).arg(body.to_string());
        }
        let output = request.arg(format!("http://{}{path}", self.address)).output().ok()?;
        output.status.success().then(|| serde_json::from_slice(&output.stdout).ok()).flatten()
    }
}

impl Session<'_> {
    pub(super) fn mark_local_ollama_thread(&mut self, thread: &str) {
        if let Some(process) = &mut self.process {
            process.local_threads.insert(thread.to_owned(), self.account_generation);
        }
    }

    pub(super) fn record_local_ollama_thread(&mut self, thread: &str, binding: &Binding) -> io::Result<()> {
        self.replies.save_local_ollama_binding(thread, binding)?;
        self.mark_local_ollama_thread(thread);
        Ok(())
    }

    pub(super) fn can_start_local_model(&mut self, workspace: &Path, options: &TurnOptions) -> Option<Binding> {
        let model = model_name(options.model.as_deref()?)?;
        (self.replies.0.is_some()
            && (workspace == self.workspace || self.allows_native_workspace(workspace))
            && self.process.as_mut().is_some_and(|process| process.has_local_model(model)))
            .then(|| Binding { model: model.to_owned(), workspace: workspace.to_owned() })
    }

    pub(super) fn confirm_new_chat_route(
        &mut self, thread: &str, workspace: &Path, options: &TurnOptions, result: &Value,
    ) -> bool {
        if options.model.as_deref().is_some_and(is_local_ollama_model) {
            return self.can_start_local_model(workspace, options).is_some_and(|local| {
                local.confirms(result, thread) && self.record_local_ollama_thread(thread, &local).is_ok()
            });
        }
        result["modelProvider"] != PROVIDER && result["thread"]["modelProvider"] != PROVIDER
    }

    pub(super) fn prepare_ollama_turn(
        &mut self, thread: &str, workspace: &Path, options: &mut TurnOptions,
    ) -> Result<(), NativeSendError> {
        let binding = self.replies.local_ollama_binding(thread).map_err(|_| NativeSendError::Unavailable)?;
        let Some(mut binding) = binding else {
            if options.model.as_deref().is_some_and(is_local_ollama_model) {
                return Err(NativeSendError::WrongProvider);
            }
            return Ok(());
        };
        if workspace != binding.workspace {
            return Err(NativeSendError::WrongWorkspace);
        }
        let Some(process) = self.process.as_mut().filter(|process| {
            process.local_threads.get(thread) == Some(&self.account_generation)
        }) else {
            return Err(NativeSendError::Unavailable);
        };
        let mut model_changed = false;
        if let Some(id) = &options.model {
            let model = model_name(id).ok_or(NativeSendError::WrongProvider)?;
            if model != binding.model {
                binding.model = model.to_owned();
                model_changed = true;
            }
        }
        if !process.has_local_model(&binding.model) {
            return Err(NativeSendError::Unavailable);
        }
        if model_changed {
            self.replies.save_local_ollama_binding(thread, &binding).map_err(|_| NativeSendError::Unavailable)?;
        }
        options.model = Some(binding.model);
        options.effort = None;
        options.service_tier = None;
        Ok(())
    }

    pub(super) fn refuse_ollama_work(&self, error: NativeSendError, reply: Option<NativeSendReply>) -> io::Result<()> {
        if let Some(reply) = reply {
            reply.finish(Err(error));
            return Ok(());
        }
        self.event(Event::Finished(UNAVAILABLE.into()))
    }

    pub(super) fn request_ollama_catalog(&mut self, target: CatalogTarget) -> io::Result<()> {
        if self.process.as_ref().is_some_and(|process| {
            process.ollama.is_some() || matches!(&target, CatalogTarget::Owner(_))
        }) {
            self.request(
                Pending::OllamaProviders(target, self.account_generation), "modelProvider/list", json!({}),
            )
        } else {
            self.finish_ollama_catalog(target, self.account_generation, &Value::Null)
        }
    }

    pub(super) fn finish_ollama_catalog(
        &mut self, target: CatalogTarget, generation: u64, providers: &Value,
    ) -> io::Result<()> {
        if generation != self.account_generation {
            return Ok(());
        }
        let had_local_models = self.process.as_ref().is_some_and(|process| !process.local_models.is_empty());
        let local = self.process.as_mut().map_or(&[][..], |process| {
            process.local_models = process.ollama.as_mut()
                .filter(|runtime| runtime.matches_provider(providers))
                .map_or_else(Vec::new, Runtime::models);
            process.local_models.as_slice()
        });
        let hosted = crate::handoff::HostedCodexProvider::selected(providers);
        match target {
            CatalogTarget::Desktop(mut models) => {
                let has_local_models = !local.is_empty();
                models.retain(|model| !is_local_ollama_model(&model.id));
                models.extend(local.iter().cloned());
                if had_local_models || has_local_models {
                    self.event(Event::HostedCodexProvider(hosted.filter(|_| has_local_models)))?;
                }
                if self.claude.set_codex_models(models) {
                    self.event(Event::Models(self.claude.models()))?;
                }
            }
            CatalogTarget::Owner(reply) => {
                let models = local.iter().map(|model| NativeModel {
                    id: model.id.clone(), label: model.name.clone(),
                    efforts: model.efforts.clone(), service_tiers: model.service_tiers.clone(),
                }).collect();
                let _ = reply.send(Ok(LocalOllamaCatalog { models, hosted }));
            }
        }
        Ok(())
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        if self.alive() {
            kill_group(self.child.id());
            let _ = self.child.wait();
        }
    }
}

fn provider_at(response: &Value, url: &str) -> bool {
    response["data"].as_array().is_some_and(|providers| {
        providers.iter().any(|entry| {
            entry["id"] == PROVIDER && entry["baseUrl"] == url
                && entry["settings"]["type"] == "customGateway"
                && entry["settings"]["auth"]["mode"] == "none"
        })
    })
}

fn installed_name(tag: &Value) -> Option<&str> {
    let name = tag["name"].as_str()?;
    if tag["size"].as_u64().unwrap_or(0) == 0
        || tag["digest"].as_str().is_none_or(|digest| digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()))
        || name.ends_with("-cloud")
        || !tag["remote_host"].is_null() || !tag["remote_model"].is_null()
    {
        return None;
    }
    model_name(&format!("{MODEL_PREFIX}{name}")).is_some().then_some(name)
}

fn tool_model(show: &Value) -> bool {
    show["remote_host"].is_null() && show["remote_model"].is_null()
        && show["capabilities"].as_array().is_some_and(|capabilities| capabilities.iter().any(|entry| entry == "tools"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_accepts_anonymous_app_server_route_to_the_owned_listener() {
        let url = "http://127.0.0.1:9404/v1";
        let mut result = json!({"data":[{
            "id":PROVIDER,"baseUrl":url,"settings":{"type":"customGateway","auth":{"mode":"none"}}
        }]});
        assert!(provider_at(&result, url));
        result["data"][0]["baseUrl"] = json!("https://api.example.invalid/v1");
        assert!(!provider_at(&result, url));
        result["data"][0]["baseUrl"] = json!(url);
        result["data"][0]["settings"]["auth"]["mode"] = json!("environmentVariable");
        assert!(!provider_at(&result, url));
    }

    #[test]
    fn catalog_uses_downloaded_tool_models() {
        let mut tag = json!({"name":"qwen2.5:0.5b","size":338276743,"digest":"d".repeat(64)});
        assert_eq!(installed_name(&tag), Some("qwen2.5:0.5b"));
        tag["size"] = json!(0);
        assert_eq!(installed_name(&tag), None);
        assert!(!tool_model(&json!({"capabilities":["completion"]})));
        assert!(!tool_model(&json!({"capabilities":["tools"],"remote_host":"https://example.invalid"})));
        assert!(tool_model(&json!({"capabilities":["completion","tools"]})));
    }
}
