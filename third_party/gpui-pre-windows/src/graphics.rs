// Modified for ClipboardX: the CPU backend is independent of the optional D3D11 renderer.
mod cpu;
pub(crate) use cpu::{GraphicsRenderer, GraphicsSession};
