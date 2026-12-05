# `codecs/`

**Invariant:** Pure Sans-I/O third-party wire protocol codecs that depend only on `core/anix-proto`, with zero HTTP clients, async runtimes, OS syscalls, or OAuth flows. Neither `core/*` nor `host/anix-core` may depend on `codecs/*`.

- [`anix-llm-codec/`](anix-llm-codec/) — `#![no_std]` + `alloc` HTTP/SSE request encoder, incremental stream decoder, `/models` discovery codec, two-step media resolver, and HTTP error classifier for OpenAI Responses, OpenAI Compat, and Anthropic Messages.
