//! The wire layer: decoding OpenAI (chat and Responses), Ollama, and Anthropic
//! request bodies into the kernel's chat model and encoding the kernel's output
//! back into each dialect's response shape, plus TypeSafe's System One request,
//! which is carried through rather than modeled.

pub mod anthropic;
pub mod multipart;
pub mod ollama;
pub mod openai;
pub mod param_decoding;
pub mod responses;
pub mod timestamp;
pub mod typesafe;
