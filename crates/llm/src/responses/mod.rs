//! The OpenAI Responses API, independent of the transport: the request
//! input rendered from the history, the response output converted back into
//! content blocks, and the streamed events reduced to a response. The HTTP
//! client (`openai_responses`) and the WebSocket client
//! (`openai_responses_ws`) keep only their transport.

pub(crate) mod error;
pub(crate) mod input;
pub(crate) mod output;
pub(crate) mod stream;
