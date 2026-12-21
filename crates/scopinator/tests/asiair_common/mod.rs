//! A fake ASIAIR set up for the backend tests.
#![allow(dead_code)]

use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;

use scopinator::backend::asiair::{AsiairBackend, AsiairConfig};
use scopinator::{ScopinatorError, UnifiedEventBus};

use crate::common::FakeAir;

/// The configuration that reaches `fake`'s three services.
pub fn config_for(fake: &FakeAir) -> AsiairConfig {
    AsiairConfig::default()
        .with_ports(
            fake.main_addr.port(),
            fake.mount_addr.port(),
            fake.image_addr.port(),
        )
        .with_connect_timeout(Duration::from_secs(5))
        .with_request_timeout(Duration::from_secs(5))
}

pub async fn connect(config: AsiairConfig) -> Result<AsiairBackend, ScopinatorError> {
    AsiairBackend::connect(
        Ipv4Addr::LOCALHOST,
        config,
        Arc::new(UnifiedEventBus::new(64)),
    )
    .await
}
