#![cfg(not(target_arch = "wasm32"))]

#[path = "cases/component_generic_rust_consumer.rs"]
mod component_generic_rust_consumer;
#[path = "cases/component_resource_rust_consumer.rs"]
mod component_resource_rust_consumer;
#[path = "cases/component_rich_rust_consumer.rs"]
mod component_rich_rust_consumer;
#[path = "cases/component_rust_consumer.rs"]
mod component_rust_consumer;
#[path = "cases/component_rust_producer_restrict_consumer.rs"]
mod component_rust_producer_restrict_consumer;
#[path = "cases/resource_component_probe.rs"]
mod resource_component_probe;
