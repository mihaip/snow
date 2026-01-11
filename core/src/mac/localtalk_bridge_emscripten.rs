//! LocalTalk bridge stub for Emscripten, where serial bridges are unsupported.

pub struct LocalTalkBridge;

impl LocalTalkBridge {
    pub fn wire_debug() -> bool {
        false
    }
}
