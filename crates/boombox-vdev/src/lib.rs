//! Boom-Box's own audio devices, with no driver of our own: pretend USB
//! sound cards served over USB/IP, which usbip-win2 attaches so Windows'
//! own USB audio driver creates the devices. See docs/VIRTUAL-DEVICES.md.

pub mod attach;
pub mod descriptors;
pub mod usbip;
