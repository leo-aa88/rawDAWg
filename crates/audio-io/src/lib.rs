//! Audio device layer (PLAT-02). Enumeration and negotiation happen off the
//! real-time thread; the output stream callback only pulls prepared f32 frames
//! from a [`RenderSource`] and converts sample formats at the edge.

pub mod buffer;
pub mod capture;
pub mod capture_writer;
pub mod devices;
pub mod stream;

pub use buffer::{BufferPlan, BufferRange, BufferReport, buffer_choices, plan_buffer};
pub use devices::{AudioBackend, DeviceInfo, DeviceSnapshot, HostInfo, SupportedRange, compiled_backends, enumerate, enumerate_for};
pub use stream::{OutputStream, PreparedOutput, RenderSource, StreamConfigRequest, StreamError, StreamStatus};
