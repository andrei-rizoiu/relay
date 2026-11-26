//! Build-time settings; unit tests always use the committed example.
#[cfg(not(test))]
include!(concat!(env!("OUT_DIR"), "/relay_local.rs"));
#[cfg(test)]
include!(concat!(env!("OUT_DIR"), "/relay_local_example.rs"));
