//! Adapter selection that works on multi-GPU machines.
//!
//! `WGPU_ADAPTER_NAME=<substring>` follows wgpu's own convention (case-insensitive
//! match on the adapter name). `WGPU_ADAPTER_INDEX=<n>` picks the n-th adapter in
//! enumeration order, which is the only way to choose between two identical
//! cards. With neither set, wgpu's high-performance default is used. Benchmark
//! numbers are only meaningful on an otherwise idle GPU, so pin one explicitly
//! when the machine has more than one. The candidate list printed on stderr
//! includes each adapter's PCI bus id so it can be matched against `nvidia-smi`.

/// Pick an adapter per the environment, printing the candidates when one is pinned.
pub async fn pick(instance: &wgpu::Instance) -> wgpu::Adapter {
    let by_index = std::env::var("WGPU_ADAPTER_INDEX").ok();
    let by_name = std::env::var("WGPU_ADAPTER_NAME")
        .ok()
        .map(|s| s.to_lowercase());
    if by_index.is_none() && by_name.is_none() {
        return instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                ..Default::default()
            })
            .await
            .expect("no GPU adapter found");
    }

    let adapters = instance.enumerate_adapters(wgpu::Backends::all()).await;
    eprintln!("adapters:");
    for (i, a) in adapters.iter().enumerate() {
        let info = a.get_info();
        eprintln!(
            "  [{i}] {} ({:?}, {:?}) pci {}",
            info.name, info.backend, info.device_type, info.device_pci_bus_id
        );
    }
    let chosen = match (by_index, by_name) {
        (Some(i), _) => {
            let i: usize = i.parse().expect("WGPU_ADAPTER_INDEX must be an integer");
            adapters.into_iter().nth(i)
        }
        (None, Some(name)) => adapters
            .into_iter()
            .find(|a| a.get_info().name.to_lowercase().contains(&name)),
        (None, None) => unreachable!(),
    };
    let chosen = chosen.expect("no adapter matches WGPU_ADAPTER_INDEX / WGPU_ADAPTER_NAME");
    let info = chosen.get_info();
    eprintln!("picked: {} pci {}", info.name, info.device_pci_bus_id);
    chosen
}
