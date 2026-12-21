//! Access to the Philips Hue bridge.

mod client;
pub mod color_names;
pub mod discovery;
pub mod groups;
pub mod lights;
#[cfg(test)]
pub mod testing;
mod tls;

#[cfg(test)]
pub use client::ClientOptions;
pub use client::{BridgeInfo, HueClient, HueError};
