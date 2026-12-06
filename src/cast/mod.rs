//! Google Cast playback for radio zones.

mod announce;
mod device;
mod discovery;
mod id;
mod manager;
mod matcher;
mod session;
mod sync;

pub use announce::{play_announcement, Announcement};
pub use device::CastDeviceInfo;
pub use id::cast_device_ids_match;
pub use manager::{CastDone, CastPlaybackManager};
pub use matcher::{known_cast_devices, warm_known_cast_devices};
pub use sync::CastRemoteUpdate;
