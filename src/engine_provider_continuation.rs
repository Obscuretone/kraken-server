use super::*;
use crate::handoff::{HostedCodexProvider, ReviewedContext};

pub(super) const REFUSED: &str = "Kraken couldn’t confirm the reviewed provider change. Your draft is still here.";
pub(super) const PREFLIGHT_TIMEOUT: Duration = Duration::from_secs(12);

pub(super) struct Continuation {
    review: ReviewedContext,
    options: TurnOptions,
    prompt: Prompt,
    generation: u64,
    owner: Option<Sender<Result<String, NativeSendError>>>,
    safety: Option<ChatSafety>,
    pub(super) expires: Instant,
}

pub(super) enum Step {
    Source,
    Provider(Option<String>),
    Configuration(Option<String>),
    Create,
}

impl Session<'_> {
    pub(super) fn start_provider_continuation(
        &mut self, review: ReviewedContext, prompt: Prompt, options: TurnOptions,
        owner: Option<Sender<Result<String, NativeSendError>>>, safety: Option<ChatSafety>,
    ) -> io::Result<()> {
        let job = Continuation {
            review, options, prompt, generation: self.account_generation, owner, safety,
            expires: Instant::now() + PREFLIGHT_TIMEOUT,
        };
        let destination_valid = if let Some(hosted) = &job.review.hosted {
            hosted.id != engine_ollama::PROVIDER && !is_local_ollama_model(&job.review.model)
                && !engine_claude::is_model(&job.review.model)
        } else {
            engine_ollama::model_name(&job.review.model).is_some()
                || (job.owner.is_some() && job.review.switches_hosted_providers())
        };
        if job.prompt.is_empty()
            || !valid_id(&job.review.source)
            || job.review.text.trim().is_empty()
            || job.review.text.len() > INPUT_LIMIT
            || job.options.model.as_ref() != Some(&job.review.model)
            || !valid_id(&job.review.model)
            || !destination_valid
        {
            return self.fail_provider_continuation(job, Step::Source, NativeSendError::InvalidInput);
        }
        if self.process.is_none() || self.login.is_some() || self.transient_requests() + 2 >= REQUEST_LIMIT
            || !self.continuation_source_ready(&job)
            || self.requests.values().any(|(pending, _)| match pending {
                Pending::ProviderContinuation(other, _) => other.review.source == job.review.source,
                _ => false,
            })
        {
            return self.fail_provider_continuation(job, Step::Source, NativeSendError::Busy);
        }
        if claude_store::is_thread(&job.review.source) {
            if !self.can_continue_saved_claude(&job.review.source, &job.review.workspace) {
                return self.fail_provider_continuation(job, Step::Source, NativeSendError::WrongWorkspace);
            }
            return self.request(Pending::ProviderContinuation(job, Step::Provider(None)), "modelProvider/list", json!({}));
        }
        let params = json!({"threadId":job.review.source,"includeTurns":false});
        self.request(Pending::ProviderContinuation(job, Step::Source), "thread/read", params)
    }

    fn continuation_source_ready(&self, job: &Continuation) -> bool {
        let source = &job.review.source;
        let workspace = &job.review.workspace;
        job.generation == self.account_generation
            && (job.owner.is_some() || self.thread.as_ref() == Some(source))
            && (workspace == self.workspace || self.allows_native_workspace(workspace))
            && self.replies.local_ollama_binding(source).is_ok_and(|binding| {
                match binding {
                    Some(binding) => job.review.hosted.is_some() && binding.workspace == *workspace,
                    None => job.review.targets_local_ollama()
                        || (job.owner.is_some() && job.review.switches_hosted_providers()),
                }
            })
            && self.provider_source_idle(source, workspace)
    }

    pub(super) fn fail_provider_continuation(
        &mut self, job: Continuation, step: Step, error: NativeSendError,
    ) -> io::Result<()> {
        if let Step::Provider(Some(thread)) | Step::Configuration(Some(thread)) = step
            && self.thread.as_deref() != Some(&thread)
            && !self.codex_turn_claimed(&thread)
        {
            self.unsubscribe(&thread)?;
        }
        if let Some(reply) = job.owner {
            let _ = reply.send(Err(error));
            Ok(())
        } else {
            self.event(Event::Finished(REFUSED.into()))
        }
    }

    pub(super) fn advance_provider_continuation(
        &mut self, job: Continuation, step: Step, result: &Value,
    ) -> io::Result<()> {
        if Instant::now() >= job.expires {
            return self.fail_provider_continuation(job, step, NativeSendError::Unavailable);
        }
        if !self.continuation_source_ready(&job) {
            return self.fail_provider_continuation(job, step, NativeSendError::Busy);
        }
        let runtime = self.process.as_ref().and_then(|process| process.ollama.as_ref());
        match step {
            Step::Source => {
                let row = &result["thread"];
                let source_provider_matches = saved_codex_provider(row).is_ok_and(|provider| {
                    provider.is_some_and(|id| (id == engine_ollama::PROVIDER) == job.review.hosted.is_some())
                });
                if row["status"]["type"] == "active" {
                    return self.fail_provider_continuation(job, step, NativeSendError::Busy);
                }
                if row["id"].as_str() != Some(job.review.source.as_str())
                    || !source_provider_matches
                    || row["ephemeral"] != false
                    || row["archived"] == true
                    || !row["cwd"].as_str().is_some_and(|cwd| {
                        native_workspace_matches(Path::new(cwd), &job.review.workspace)
                    })
                {
                    return self.fail_provider_continuation(job, step, NativeSendError::WrongProvider);
                }
                if engine_claude::is_model(&job.review.model)
                    && let Some(reply) = job.owner
                {
                    return self.claude_continue_on_owner(job.review, job.prompt, job.options, reply, job.safety);
                }
                self.request(Pending::ProviderContinuation(job, Step::Provider(None)), "modelProvider/list", json!({}))
            }
            Step::Provider(thread) => {
                let verified = match &job.review.hosted {
                    Some(hosted) => HostedCodexProvider::selected(result).as_ref() == Some(hosted),
                    None => runtime.is_some_and(|runtime| runtime.matches_provider(result)),
                };
                if !verified {
                    return self.fail_provider_continuation(job, Step::Provider(thread), NativeSendError::WrongProvider);
                }
                let params = json!({"cwd":job.review.workspace,"includeLayers":false});
                self.request(Pending::ProviderContinuation(job, Step::Configuration(thread)), "config/read", params)
            }
            Step::Configuration(thread) => {
                let verified = match &job.review.hosted {
                    Some(hosted) => hosted.matches_workspace_config(result),
                    None => runtime.is_some_and(|runtime| runtime.matches_workspace_config(result)),
                };
                if !verified {
                    return self.fail_provider_continuation(job, Step::Configuration(thread), NativeSendError::WrongProvider);
                }
                let local = if job.review.targets_local_ollama() {
                    let Some(binding) = self.can_start_local_model(&job.review.workspace, &job.options) else {
                        return self.fail_provider_continuation(job, Step::Configuration(thread), NativeSendError::Unavailable);
                    };
                    Some(binding)
                } else {
                    None
                };
                if let Some(thread) = thread {
                    if claude_store::is_thread(&job.review.source)
                        && !self.can_continue_saved_claude(&job.review.source, &job.review.workspace)
                    {
                        return self.fail_provider_continuation(job, Step::Configuration(Some(thread)), NativeSendError::WrongWorkspace);
                    }
                    if let Some(local) = local
                        && self.record_local_ollama_thread(&thread, &local).is_err()
                    {
                        return self.fail_provider_continuation(job, Step::Configuration(Some(thread)), NativeSendError::Unavailable);
                    }
                    let Some(input) = job.prompt.input() else {
                        return self.fail_provider_continuation(job, Step::Configuration(Some(thread)), NativeSendError::InvalidInput);
                    };
                    return self.send_provider_continuation(job, thread, input);
                }
                let mut params = self.new_thread_params(&job.review.workspace, Some(&job.review.model));
                if let Some(local) = local {
                    local.apply_to_start(&mut params);
                } else if let Some(hosted) = &job.review.hosted {
                    params["modelProvider"] = json!(hosted.id);
                    params["allowProviderModelFallback"] = json!(false);
                    params["ephemeral"] = json!(false);
                }
                self.request(Pending::ProviderContinuation(job, Step::Create), "thread/start", params)
            }
            Step::Create => {
                let Some(thread) = thread_id(result).ok().filter(|thread| thread != &job.review.source) else {
                    return self.fail_provider_continuation(job, step, NativeSendError::WrongProvider);
                };
                let provider_and_model = if let Some(hosted) = &job.review.hosted {
                    codex_provider_matches(result, &hosted.id)
                        && result["model"].as_str() == Some(&job.review.model)
                } else {
                    codex_provider_matches(result, engine_ollama::PROVIDER)
                        && result["model"].as_str() == engine_ollama::model_name(&job.review.model)
                };
                if !provider_and_model
                    || result["thread"]["ephemeral"] != false
                    || !result["thread"]["cwd"].as_str().is_some_and(|cwd| {
                        native_workspace_matches(Path::new(cwd), &job.review.workspace)
                    })
                    || result["cwd"].as_str().is_some_and(|cwd| {
                        !native_workspace_matches(Path::new(cwd), &job.review.workspace)
                    })
                {
                    return self.fail_provider_continuation(job, Step::Provider(Some(thread)), NativeSendError::WrongProvider);
                }
                self.request(Pending::ProviderContinuation(job, Step::Provider(Some(thread))), "modelProvider/list", json!({}))
            }
        }
    }

    fn send_provider_continuation(&mut self, job: Continuation, thread: String, input: Vec<Value>) -> io::Result<()> {
        let reply = if let Some(reply) = job.owner {
            self.remember_native_draft(thread.clone(), job.review.workspace.clone());
            Some(NativeSendReply(Some(NativeTurnReceipt::Continuation { reply, thread: thread.clone() }), job.safety))
        } else {
            self.detach()?;
            self.thread = Some(thread.clone());
            self.event(Event::Attached(thread.clone()))?;
            None
        };
        self.remember_chat(&thread, &job.review.workspace);
        self.unstarted_chats.insert(thread.clone());
        self.send_turn_in_thread(thread, job.review.workspace, input, job.options, reply, Some(job.review.text))
    }
}
