//! The OpenAI Responses handler: `POST /v1/responses`.
//!
//! This is the dialect Codex speaks, and the only one it speaks. A failure
//! after the stream has begun goes out as `response.failed` built from the
//! reply so far, rather than through the shared OpenAI failure frame, because
//! a Responses client waits for a terminal response event and fails the turn
//! on anything else.

use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use kernel::capabilities::{CapabilityChunk, GenerationStats};

use super::stream::{DEFAULT_RUN_TIMEOUT_SECONDS, race_timeout};
use super::{
    Dispatched, GatewayHandling, HandlerFuture, completion_id, dispatch, respond_json_with,
    runtime_failed,
};
use crate::auto_route::RouteRequest;
use crate::error::{GatewayError, GatewayErrorKind};
use crate::identity::GatewayIdentity;
use crate::port::GatewayPort;
use crate::request::GatewayRequest;
use crate::responder::GatewayResponder;
use crate::wire::responses::events::ResponseStream;
use crate::wire::responses::{decode_responses_request, responses_payload};
use crate::wire::timestamp::now_unix_seconds;

/// The Responses handler.
pub struct OpenAIResponsesHandler {
    /// How long a streamed run may take before it times out.
    pub run_timeout_seconds: u64,
}

impl Default for OpenAIResponsesHandler {
    fn default() -> Self {
        Self {
            run_timeout_seconds: DEFAULT_RUN_TIMEOUT_SECONDS,
        }
    }
}

impl GatewayHandling for OpenAIResponsesHandler {
    fn handle<'a>(
        &'a self,
        request: &'a GatewayRequest,
        identity: &'a GatewayIdentity,
        port: &'a dyn GatewayPort,
        responder: &'a GatewayResponder,
    ) -> HandlerFuture<'a> {
        Box::pin(async move {
            let decoded = decode_responses_request(request.decoded_json()?)?;
            let payload = responses_payload(&decoded);
            let routing = RouteRequest::chat(&decoded.messages, &decoded.tools);
            let Dispatched {
                mut stream,
                headers,
                outcome,
            } = dispatch(
                port,
                identity,
                &decoded.model,
                &decoded.sampling,
                payload,
                routing,
            )
            .await?;

            let id = completion_id("resp_");
            let mut reply = ResponseStream::new(
                &id,
                &decoded.model,
                now_unix_seconds(),
                decoded.custom_tools,
            );

            if decoded.stream {
                let body = responder.begin_stream_with(200, "text/event-stream", headers)?;
                // Shared with the failure path below, which still needs the
                // reply after a timeout has dropped the drain mid-run.
                let reply = Mutex::new(reply);
                let drain = async {
                    body.write(lock(&reply).start());
                    let mut final_stats: Option<GenerationStats> = None;
                    while let Some(result) = stream.recv().await {
                        let chunk = result.map_err(runtime_failed)?;
                        let frames = match chunk {
                            CapabilityChunk::Text(text) => lock(&reply).text(&text),
                            CapabilityChunk::Thinking(text) => lock(&reply).reasoning(&text),
                            CapabilityChunk::ToolCall(call) => lock(&reply).tool_call(&call),
                            CapabilityChunk::Done(stats) => {
                                final_stats = stats;
                                continue;
                            }
                            _ => continue,
                        };
                        body.write(frames);
                    }
                    body.write(lock(&reply).finish(final_stats.as_ref()));
                    body.end();
                    Ok::<(), GatewayError>(())
                };
                let seconds = self.run_timeout_seconds;
                match race_timeout(Duration::from_secs(seconds), drain).await {
                    Ok(false) => {}
                    Ok(true) => {
                        let message = format!("the request timed out after {seconds}s");
                        body.write(lock(&reply).failed("timeout", &message));
                        body.end();
                    }
                    Err(error) => {
                        body.write(lock(&reply).failed(&failure_code(&error), &error.message));
                        body.end();
                        return Err(error);
                    }
                }
            } else {
                // Fed in arrival order, as the stream is, so the unary reply
                // keeps reasoning and the order text and calls came in.
                let mut final_stats: Option<GenerationStats> = None;
                while let Some(result) = stream.recv().await {
                    match result.map_err(runtime_failed)? {
                        CapabilityChunk::Text(text) => {
                            reply.text(&text);
                        }
                        CapabilityChunk::Thinking(text) => {
                            reply.reasoning(&text);
                        }
                        CapabilityChunk::ToolCall(call) => {
                            reply.tool_call(&call);
                        }
                        CapabilityChunk::Done(stats) => final_stats = stats,
                        _ => {}
                    }
                }
                let value = reply.into_response(final_stats.as_ref());
                respond_json_with(responder, &value, headers);
            }
            Ok(outcome)
        })
    }
}

/// The reply, whoever held it last. Nothing panics while holding it, so a
/// poisoned lock still guards a whole reply.
fn lock(reply: &Mutex<ResponseStream>) -> MutexGuard<'_, ResponseStream> {
    reply.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The `error.code` of a `response.failed` for `error`. A Responses client
/// decides from the code whether to retry: a request it sent wrong is
/// `invalid_prompt`, which is final, where an unknown code reads as a dropped
/// stream worth retrying.
fn failure_code(error: &GatewayError) -> String {
    const OVERFLOW: &str = "context_length_exceeded";
    let code = error.wire_code();
    match error.kind {
        GatewayErrorKind::Overloaded => "server_is_overloaded".to_owned(),
        GatewayErrorKind::BadRequest if code.as_deref() == Some(OVERFLOW) => OVERFLOW.to_owned(),
        GatewayErrorKind::BadRequest => "invalid_prompt".to_owned(),
        _ => code.unwrap_or_else(|| "server_error".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_the_runtime_refused_is_final_and_a_crash_is_not() {
        let refused = GatewayError::new(GatewayErrorKind::BadRequest, "no");
        assert_eq!(failure_code(&refused), "invalid_prompt");
        let crashed = GatewayError::new(GatewayErrorKind::ServerError, "boom");
        assert_eq!(failure_code(&crashed), "server_error");
        let overflow = GatewayError::new(GatewayErrorKind::BadRequest, "too long")
            .with_code("context_length_exceeded");
        assert_eq!(failure_code(&overflow), "context_length_exceeded");
        let unsupported = GatewayError::new(GatewayErrorKind::BadRequest, "no top_k")
            .with_code("unsupported_parameter");
        assert_eq!(failure_code(&unsupported), "invalid_prompt");
        let busy = GatewayError::new(GatewayErrorKind::Overloaded, "busy");
        assert_eq!(failure_code(&busy), "server_is_overloaded");
        let timeout = GatewayError::new(GatewayErrorKind::Timeout, "slow");
        assert_eq!(failure_code(&timeout), "timeout");
    }
}
