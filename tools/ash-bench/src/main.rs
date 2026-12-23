//! Headless Vulkan compute benchmark & driver-ISA telemetry harness.
//! Supports:
//! - `probe`: inspect Vulkan devices, timestampPeriod, BDA, and VK_KHR_pipeline_executable_properties
//! - `bench`: run batched VK_QUERY_TYPE_TIMESTAMP compute dispatches on any .spv + dump driver stats

use anyhow::{Context, Result, anyhow};
use ash::vk;
use clap::{Parser, Subcommand};
use serde::Serialize;
use std::ffi::{CStr, CString};
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "ash-bench")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// List Vulkan devices, BDA, and pipeline-executable-properties support.
    Probe,
    /// Benchmark a compute .spv module with GPU timestamps and driver pipeline stats.
    Bench {
        #[arg(long)]
        spv: PathBuf,
        #[arg(long, default_value = "main")]
        entry: String,
        #[arg(long, default_value = "0")]
        gpu: usize,
        /// Comma-separated bindings at set=0, binding=0..:
        ///   s:<bytes>   storage buffer
        ///   u:<bytes>   uniform buffer
        ///   i:<w>x<h>   storage image (R8G8B8A8_UNORM, GENERAL layout)
        #[arg(long)]
        bindings: Option<String>,
        /// Legacy shorthand: storage buffer sizes in bytes, comma-separated
        #[arg(long, default_value = "4194304")]
        storage_bytes: String,
        /// Legacy shorthand: optional hex-encoded bytes to initialize storage buffer 0
        #[arg(long)]
        buf0_hex: Option<String>,
        /// Legacy shorthand: optional UBO size in bytes (bound after storage buffers)
        #[arg(long, default_value = "0")]
        ubo_bytes: u64,
        /// Legacy shorthand: optional hex-encoded bytes to initialize the UBO
        #[arg(long)]
        ubo_hex: Option<String>,
        /// Initialize any buffer or image binding: `<idx>:<hex>` or `<idx>:@<file>` (repeatable).
        /// Bindings without one are zero-filled.
        #[arg(long = "init")]
        inits: Vec<String>,
        /// Allocate extra device-addressable BDA storage buffers (bytes, comma-separated)
        /// and write their u64 device addresses sequentially into `--bda-target` binding.
        #[arg(long)]
        bda_buffers: Option<String>,
        /// Binding index of the root buffer that receives BDA u64 pointers (plus optional `--bda-tail-hex`)
        #[arg(long, default_value = "0")]
        bda_target: usize,
        /// Optional hex bytes appended after the BDA u64 pointers in `--bda-target`
        #[arg(long)]
        bda_tail_hex: Option<String>,
        /// Optional push constant size in bytes
        #[arg(long, default_value = "0")]
        push_bytes: u32,
        /// Optional u32 specialization constants `<id>:<val>` (repeatable)
        #[arg(long = "spec-const")]
        spec_consts: Vec<String>,
        /// Workgroup dispatch X,Y,Z
        #[arg(long, default_value = "1024,1,1")]
        dispatch: String,
        /// Dispatches per timed sample (for GPU saturation)
        #[arg(long, default_value = "16")]
        batches: u32,
        #[arg(long, default_value = "3")]
        warmup: usize,
        #[arg(long, default_value = "20")]
        runs: usize,
    },
}

#[derive(Clone)]
enum BindingSpec {
    Storage(u64),
    Uniform(u64),
    StorageImage(u32, u32),
}

#[derive(Serialize)]
struct DeviceInfo {
    index: usize,
    name: String,
    vendor_id: u32,
    device_id: u32,
    driver_version: u32,
    timestamp_period_ns: f32,
    pipeline_executable_properties: bool,
    buffer_device_address: bool,
}

#[derive(Serialize)]
struct ExecStat {
    name: String,
    description: String,
    value: String,
}

#[derive(Serialize)]
struct ExecInfo {
    name: String,
    subgroup_size: u32,
    stats: Vec<ExecStat>,
}

#[derive(Serialize)]
struct BenchReport {
    device: DeviceInfo,
    spv: String,
    entry: String,
    dispatch: [u32; 3],
    batches: u32,
    runs: usize,
    pipeline_executables: Vec<ExecInfo>,
    batch_ms_min: f64,
    batch_ms_p25: f64,
    batch_ms_median: f64,
    batch_ms_p75: f64,
    batch_ms_max: f64,
    batch_ms_mean: f64,
    batch_ms_rsd_pct: f64,
    wall_ms_min: f64,
    wall_ms_median: f64,
    per_dispatch_ms_median: f64,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let entry = unsafe { ash::Entry::load()? };
    let app_name = CString::new("ash-bench")?;
    let app_info = vk::ApplicationInfo::default()
        .application_name(&app_name)
        .api_version(vk::API_VERSION_1_2);
    let inst_info = vk::InstanceCreateInfo::default().application_info(&app_info);
    let instance = unsafe { entry.create_instance(&inst_info, None)? };

    let res = match cli.cmd {
        Cmd::Probe => run_probe(&instance),
        Cmd::Bench {
            spv,
            entry,
            gpu,
            bindings,
            storage_bytes,
            buf0_hex,
            ubo_bytes,
            ubo_hex,
            inits,
            bda_buffers,
            bda_target,
            bda_tail_hex,
            push_bytes,
            spec_consts,
            dispatch,
            batches,
            warmup,
            runs,
        } => {
            let specs = parse_bindings(bindings.as_deref(), &storage_bytes, ubo_bytes)?;
            let mut init_map: Vec<(usize, Vec<u8>)> = Vec::new();
            if let Some(h) = buf0_hex.as_deref() {
                init_map.push((0, decode_hex(h)?));
            }
            if let Some(h) = ubo_hex.as_deref() {
                let ubo_idx = specs
                    .iter()
                    .rposition(|s| matches!(s, BindingSpec::Uniform(_)))
                    .ok_or_else(|| anyhow!("--ubo-hex passed without a uniform buffer"))?;
                init_map.push((ubo_idx, decode_hex(h)?));
            }
            for item in &inits {
                let (idx_s, hex_s) = item
                    .split_once(':')
                    .ok_or_else(|| anyhow!("--init must be <idx>:<hex> or <idx>:@<file>"))?;
                init_map.push((idx_s.parse()?, decode_hex(hex_s)?));
            }
            let bda_sizes: Vec<u64> = match bda_buffers.as_deref() {
                Some(s) if !s.trim().is_empty() => s
                    .split(',')
                    .map(|x| x.trim().parse::<u64>())
                    .collect::<std::result::Result<_, _>>()?,
                _ => Vec::new(),
            };
            let bda_tail = match bda_tail_hex.as_deref() {
                Some(h) => decode_hex(h)?,
                None => Vec::new(),
            };
            let specs_c: Vec<(u32, u32)> = spec_consts
                .iter()
                .map(|s| {
                    let (id_s, val_s) = s
                        .split_once(':')
                        .ok_or_else(|| anyhow!("--spec-const must be <id>:<u32>"))?;
                    Ok((id_s.parse()?, val_s.parse()?))
                })
                .collect::<Result<_>>()?;

            run_bench(
                &instance,
                gpu,
                &spv,
                &entry,
                &specs,
                &init_map,
                &bda_sizes,
                bda_target,
                &bda_tail,
                push_bytes,
                &specs_c,
                &dispatch,
                batches,
                warmup,
                runs,
            )
        }
    };

    unsafe { instance.destroy_instance(None) };
    res
}

fn parse_bindings(
    bindings: Option<&str>,
    storage_bytes: &str,
    ubo_bytes: u64,
) -> Result<Vec<BindingSpec>> {
    if let Some(b) = bindings {
        let mut out = Vec::new();
        for tok in b.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(sz) = tok.strip_prefix("s:") {
                out.push(BindingSpec::Storage(sz.parse()?));
            } else if let Some(sz) = tok.strip_prefix("u:") {
                out.push(BindingSpec::Uniform(sz.parse()?));
            } else if let Some(dims) = tok.strip_prefix("i:") {
                let (w, h) = dims
                    .split_once('x')
                    .ok_or_else(|| anyhow!("image spec must be i:<w>x<h>"))?;
                out.push(BindingSpec::StorageImage(w.parse()?, h.parse()?));
            } else {
                return Err(anyhow!("unknown binding spec: {tok}"));
            }
        }
        return Ok(out);
    }
    let mut out = Vec::new();
    for s in storage_bytes.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        out.push(BindingSpec::Storage(s.parse()?));
    }
    if ubo_bytes > 0 {
        out.push(BindingSpec::Uniform(ubo_bytes));
    }
    Ok(out)
}

fn inspect_device(instance: &ash::Instance, pdev: vk::PhysicalDevice, index: usize) -> Result<DeviceInfo> {
    let props = unsafe { instance.get_physical_device_properties(pdev) };
    let exts = unsafe { instance.enumerate_device_extension_properties(pdev)? };
    let has_ext = |target: &[u8]| {
        exts.iter().any(|e| {
            let name = unsafe { CStr::from_ptr(e.extension_name.as_ptr()) };
            name.to_bytes() == target
        })
    };
    let mut bda_feat = vk::PhysicalDeviceBufferDeviceAddressFeatures::default();
    let mut feat2 = vk::PhysicalDeviceFeatures2::default().push_next(&mut bda_feat);
    unsafe { instance.get_physical_device_features2(pdev, &mut feat2) };
    let name = unsafe { CStr::from_ptr(props.device_name.as_ptr()) }
        .to_string_lossy()
        .into_owned();
    Ok(DeviceInfo {
        index,
        name,
        vendor_id: props.vendor_id,
        device_id: props.device_id,
        driver_version: props.driver_version,
        timestamp_period_ns: props.limits.timestamp_period,
        pipeline_executable_properties: has_ext(vk::KHR_PIPELINE_EXECUTABLE_PROPERTIES_NAME.to_bytes()),
        buffer_device_address: bda_feat.buffer_device_address != 0,
    })
}

fn run_probe(instance: &ash::Instance) -> Result<()> {
    let pdevs = unsafe { instance.enumerate_physical_devices()? };
    let mut infos = Vec::with_capacity(pdevs.len());
    for (i, pdev) in pdevs.into_iter().enumerate() {
        infos.push(inspect_device(instance, pdev, i)?);
    }
    println!("{}", serde_json::to_string_pretty(&infos)?);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_bench(
    instance: &ash::Instance,
    gpu_idx: usize,
    spv_path: &PathBuf,
    entry_name: &str,
    specs: &[BindingSpec],
    inits: &[(usize, Vec<u8>)],
    bda_sizes: &[u64],
    bda_target: usize,
    bda_tail: &[u8],
    push_bytes: u32,
    spec_consts: &[(u32, u32)],
    dispatch_csv: &str,
    batches: u32,
    warmup: usize,
    runs: usize,
) -> Result<()> {
    let spv_bytes = std::fs::read(spv_path).with_context(|| format!("read {}", spv_path.display()))?;
    // Pre-check entry point name in SPIR-V to avoid NVIDIA driver segfaults on missing entries.
    let module = rspirv::dr::load_bytes(&spv_bytes).map_err(|e| anyhow!("rspirv parse: {e:?}"))?;
    let available: Vec<String> = module
        .entry_points
        .iter()
        .filter_map(|inst| match inst.operands.get(2) {
            Some(rspirv::dr::Operand::LiteralString(s)) => Some(s.clone()),
            _ => None,
        })
        .collect();
    if !available.iter().any(|n| n == entry_name) {
        return Err(anyhow!(
            "entry point '{entry_name}' not found in {} (available: {available:?})",
            spv_path.display()
        ));
    }

    let pdevs = unsafe { instance.enumerate_physical_devices()? };
    let pdev = *pdevs
        .get(gpu_idx)
        .ok_or_else(|| anyhow!("gpu index {gpu_idx} out of range ({} found)", pdevs.len()))?;
    let dev_info = inspect_device(instance, pdev, gpu_idx)?;
    let use_bda = !bda_sizes.is_empty();
    if use_bda && !dev_info.buffer_device_address {
        return Err(anyhow!("device does not support bufferDeviceAddress"));
    }

    let q_families = unsafe { instance.get_physical_device_queue_family_properties(pdev) };
    let q_family = q_families
        .iter()
        .enumerate()
        .find(|(_, q)| q.queue_flags.contains(vk::QueueFlags::COMPUTE) && q.timestamp_valid_bits > 0)
        .map(|(i, _)| i as u32)
        .ok_or_else(|| anyhow!("no compute queue with timestamp support"))?;

    let priorities = [1.0f32];
    let q_info = [vk::DeviceQueueCreateInfo::default()
        .queue_family_index(q_family)
        .queue_priorities(&priorities)];

    let mut ext_names = Vec::new();
    let mut pep_feat = vk::PhysicalDevicePipelineExecutablePropertiesFeaturesKHR::default()
        .pipeline_executable_info(true);
    let mut bda_feat = vk::PhysicalDeviceBufferDeviceAddressFeatures::default()
        .buffer_device_address(true);
    let mut dev_info_builder = vk::DeviceCreateInfo::default().queue_create_infos(&q_info);
    if dev_info.pipeline_executable_properties {
        ext_names.push(vk::KHR_PIPELINE_EXECUTABLE_PROPERTIES_NAME.as_ptr());
        dev_info_builder = dev_info_builder.push_next(&mut pep_feat);
    }
    if use_bda {
        dev_info_builder = dev_info_builder.push_next(&mut bda_feat);
    }
    dev_info_builder = dev_info_builder.enabled_extension_names(&ext_names);

    let device = unsafe { instance.create_device(pdev, &dev_info_builder, None)? };
    let queue = unsafe { device.get_device_queue(q_family, 0) };

    let words = ash::util::read_spv(&mut std::io::Cursor::new(&spv_bytes))?;
    let shader_info = vk::ShaderModuleCreateInfo::default().code(&words);
    let shader = unsafe { device.create_shader_module(&shader_info, None)? };

    let d_parts: Vec<u32> = dispatch_csv
        .split(',')
        .map(|s| s.trim().parse::<u32>())
        .collect::<std::result::Result<_, _>>()?;
    if d_parts.len() != 3 {
        return Err(anyhow!("dispatch must be X,Y,Z"));
    }
    let dispatch = [d_parts[0], d_parts[1], d_parts[2]];

    let mut dsl_bindings = Vec::with_capacity(specs.len());
    for (i, spec) in specs.iter().enumerate() {
        let ty = match spec {
            BindingSpec::Storage(_) => vk::DescriptorType::STORAGE_BUFFER,
            BindingSpec::Uniform(_) => vk::DescriptorType::UNIFORM_BUFFER,
            BindingSpec::StorageImage(_, _) => vk::DescriptorType::STORAGE_IMAGE,
        };
        dsl_bindings.push(
            vk::DescriptorSetLayoutBinding::default()
                .binding(i as u32)
                .descriptor_type(ty)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::COMPUTE),
        );
    }

    let dsl_info = vk::DescriptorSetLayoutCreateInfo::default().bindings(&dsl_bindings);
    let dsl = unsafe { device.create_descriptor_set_layout(&dsl_info, None)? };
    let dsls = [dsl];
    let push_ranges = if push_bytes > 0 {
        vec![vk::PushConstantRange::default()
            .stage_flags(vk::ShaderStageFlags::COMPUTE)
            .offset(0)
            .size(push_bytes)]
    } else {
        Vec::new()
    };
    let pl_info = vk::PipelineLayoutCreateInfo::default()
        .set_layouts(&dsls)
        .push_constant_ranges(&push_ranges);
    let layout = unsafe { device.create_pipeline_layout(&pl_info, None)? };

    let spec_entries: Vec<vk::SpecializationMapEntry> = spec_consts
        .iter()
        .enumerate()
        .map(|(i, (id, _))| vk::SpecializationMapEntry {
            constant_id: *id,
            offset: (i * 4) as u32,
            size: 4,
        })
        .collect();
    let spec_data: Vec<u8> = spec_consts
        .iter()
        .flat_map(|(_, v)| v.to_le_bytes())
        .collect();
    let spec_info = vk::SpecializationInfo::default()
        .map_entries(&spec_entries)
        .data(&spec_data);

    let entry_c = CString::new(entry_name)?;
    let mut stage = vk::PipelineShaderStageCreateInfo::default()
        .stage(vk::ShaderStageFlags::COMPUTE)
        .module(shader)
        .name(&entry_c);
    if !spec_consts.is_empty() {
        stage = stage.specialization_info(&spec_info);
    }
    let mut pipe_flags = vk::PipelineCreateFlags::empty();
    if dev_info.pipeline_executable_properties {
        pipe_flags |= vk::PipelineCreateFlags::CAPTURE_STATISTICS_KHR;
    }
    let cp_info = [vk::ComputePipelineCreateInfo::default()
        .flags(pipe_flags)
        .stage(stage)
        .layout(layout)];
    let pipeline = unsafe {
        device
            .create_compute_pipelines(vk::PipelineCache::null(), &cp_info, None)
            .map_err(|(_, e)| e)?[0]
    };

    let executables = if dev_info.pipeline_executable_properties {
        query_executables(instance, &device, pipeline)?
    } else {
        Vec::new()
    };

    let mem_props = unsafe { instance.get_physical_device_memory_properties(pdev) };
    let mut buffers: Vec<(usize, vk::Buffer, u64, vk::DescriptorType)> = Vec::new();
    let mut images: Vec<(usize, vk::Image, vk::ImageView)> = Vec::new();
    let mut memories: Vec<vk::DeviceMemory> = Vec::new();

    // Allocate BDA backing buffers first if requested
    let mut bda_addrs: Vec<u64> = Vec::with_capacity(bda_sizes.len());
    for &sz in bda_sizes {
        let (b, m) = create_buffer_with_flags(
            &device,
            &mem_props,
            sz,
            vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS,
            vk::MemoryPropertyFlags::DEVICE_LOCAL,
            true,
        )?;
        let addr_info = vk::BufferDeviceAddressInfo::default().buffer(b);
        let addr = unsafe { device.get_buffer_device_address(&addr_info) };
        bda_addrs.push(addr);
        buffers.push((usize::MAX, b, sz, vk::DescriptorType::STORAGE_BUFFER));
        memories.push(m);
    }

    // Undefined memory is not an input: every buffer is device-local and written in full.
    let mut uploads: Vec<(vk::Buffer, Vec<u8>)> = Vec::new();
    for (idx, spec) in specs.iter().enumerate() {
        match *spec {
            BindingSpec::Storage(sz) | BindingSpec::Uniform(sz) => {
                let is_bda_root = use_bda && idx == bda_target;
                let init_bytes = inits.iter().rfind(|(i, _)| *i == idx).map(|(_, b)| b.as_slice());
                let host_vis = is_bda_root;
                let flags = if host_vis {
                    vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT
                } else {
                    vk::MemoryPropertyFlags::DEVICE_LOCAL
                };
                let (usage, dty) = match spec {
                    BindingSpec::Storage(_) => (
                        vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_DST,
                        vk::DescriptorType::STORAGE_BUFFER,
                    ),
                    BindingSpec::Uniform(_) => (
                        vk::BufferUsageFlags::UNIFORM_BUFFER | vk::BufferUsageFlags::TRANSFER_DST,
                        vk::DescriptorType::UNIFORM_BUFFER,
                    ),
                    _ => unreachable!(),
                };
                let (b, m) = create_buffer_with_flags(&device, &mem_props, sz, usage, flags, false)?;
                if is_bda_root {
                    let mut payload = Vec::with_capacity(bda_addrs.len() * 8 + bda_tail.len());
                    for a in &bda_addrs {
                        payload.extend_from_slice(&a.to_le_bytes());
                    }
                    payload.extend_from_slice(bda_tail);
                    if payload.len() as u64 > sz {
                        return Err(anyhow!("BDA root payload ({} B) exceeds buffer ({sz})", payload.len()));
                    }
                    unsafe {
                        let ptr = device.map_memory(m, 0, sz, vk::MemoryMapFlags::empty())? as *mut u8;
                        std::ptr::write_bytes(ptr, 0, sz as usize);
                        std::ptr::copy_nonoverlapping(payload.as_ptr(), ptr, payload.len());
                        device.unmap_memory(m);
                    }
                } else {
                    if init_bytes.is_none() && matches!(spec, BindingSpec::Uniform(_)) {
                        eprintln!("warning: uniform buffer at binding {idx} has no --init and is all zeros; a shader that reads a count from it may return early");
                    }
                    let bytes = init_bytes.unwrap_or(&[]);
                    if bytes.len() as u64 > sz {
                        return Err(anyhow!("init ({} B) exceeds binding {idx} ({sz})", bytes.len()));
                    }
                    let mut full = vec![0u8; sz as usize];
                    full[..bytes.len()].copy_from_slice(bytes);
                    uploads.push((b, full));
                }
                buffers.push((idx, b, sz, dty));
                memories.push(m);
            }
            BindingSpec::StorageImage(w, h) => {
                let (img, view, m) = create_storage_image(&device, &mem_props, w, h)?;
                images.push((idx, img, view));
                memories.push(m);
            }
        }
    }

    let n_s = specs.iter().filter(|s| matches!(s, BindingSpec::Storage(_))).count().max(1) as u32;
    let n_u = specs.iter().filter(|s| matches!(s, BindingSpec::Uniform(_))).count().max(1) as u32;
    let n_i = specs.iter().filter(|s| matches!(s, BindingSpec::StorageImage(_, _))).count().max(1) as u32;
    let pool_sizes = [
        vk::DescriptorPoolSize::default().ty(vk::DescriptorType::STORAGE_BUFFER).descriptor_count(n_s),
        vk::DescriptorPoolSize::default().ty(vk::DescriptorType::UNIFORM_BUFFER).descriptor_count(n_u),
        vk::DescriptorPoolSize::default().ty(vk::DescriptorType::STORAGE_IMAGE).descriptor_count(n_i),
    ];
    let dp_info = vk::DescriptorPoolCreateInfo::default()
        .max_sets(1)
        .pool_sizes(&pool_sizes);
    let dpool = unsafe { device.create_descriptor_pool(&dp_info, None)? };
    let ds_alloc = vk::DescriptorSetAllocateInfo::default()
        .descriptor_pool(dpool)
        .set_layouts(&dsls);
    let dset = unsafe { device.allocate_descriptor_sets(&ds_alloc)?[0] };

    let bound_bufs: Vec<_> = buffers.iter().filter(|(i, _, _, _)| *i != usize::MAX).collect();
    let buf_infos: Vec<_> = bound_bufs
        .iter()
        .map(|(_, b, sz, _)| [vk::DescriptorBufferInfo::default().buffer(*b).offset(0).range(*sz)])
        .collect();
    let img_infos: Vec<_> = images
        .iter()
        .map(|(_, _, view)| {
            [vk::DescriptorImageInfo::default()
                .image_view(*view)
                .image_layout(vk::ImageLayout::GENERAL)]
        })
        .collect();
    let mut writes: Vec<vk::WriteDescriptorSet<'_>> = bound_bufs
        .iter()
        .enumerate()
        .map(|(k, (idx, _, _, ty))| {
            vk::WriteDescriptorSet::default()
                .dst_set(dset)
                .dst_binding(*idx as u32)
                .descriptor_type(*ty)
                .buffer_info(&buf_infos[k])
        })
        .collect();
    for (k, (idx, _, _)) in images.iter().enumerate() {
        writes.push(
            vk::WriteDescriptorSet::default()
                .dst_set(dset)
                .dst_binding(*idx as u32)
                .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                .image_info(&img_infos[k]),
        );
    }
    unsafe { device.update_descriptor_sets(&writes, &[]) };

    let qpool_info = vk::QueryPoolCreateInfo::default()
        .query_type(vk::QueryType::TIMESTAMP)
        .query_count(2);
    let qpool = unsafe { device.create_query_pool(&qpool_info, None)? };

    let cpool_info = vk::CommandPoolCreateInfo::default()
        .queue_family_index(q_family)
        .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER);
    let cpool = unsafe { device.create_command_pool(&cpool_info, None)? };
    let cb_alloc = vk::CommandBufferAllocateInfo::default()
        .command_pool(cpool)
        .level(vk::CommandBufferLevel::PRIMARY)
        .command_buffer_count(1);
    let cmd = unsafe { device.allocate_command_buffers(&cb_alloc)?[0] };
    let fence = unsafe { device.create_fence(&vk::FenceCreateInfo::default(), None)? };

    for (buf, data) in &uploads {
        let n = data.len() as u64;
        let (sb, sm) = create_buffer_with_flags(&device, &mem_props, n, vk::BufferUsageFlags::TRANSFER_SRC, vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT, false)?;
        unsafe {
            let ptr = device.map_memory(sm, 0, n, vk::MemoryMapFlags::empty())? as *mut u8;
            std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len());
            device.unmap_memory(sm);
            device.begin_command_buffer(cmd, &vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT))?;
            device.cmd_copy_buffer(cmd, sb, *buf, &[vk::BufferCopy::default().size(n)]);
            device.cmd_pipeline_barrier(cmd, vk::PipelineStageFlags::TRANSFER, vk::PipelineStageFlags::COMPUTE_SHADER, vk::DependencyFlags::empty(),
                &[vk::MemoryBarrier::default().src_access_mask(vk::AccessFlags::TRANSFER_WRITE).dst_access_mask(vk::AccessFlags::SHADER_READ | vk::AccessFlags::SHADER_WRITE | vk::AccessFlags::UNIFORM_READ)], &[], &[]);
            device.end_command_buffer(cmd)?;
            device.queue_submit(queue, &[vk::SubmitInfo::default().command_buffers(&[cmd])], fence)?;
            device.wait_for_fences(&[fence], true, u64::MAX)?;
            device.reset_fences(&[fence])?;
            device.destroy_buffer(sb, None);
            device.free_memory(sm, None);
        }
    }

    // Transition storage images to GENERAL once before warmup/runs
    if !images.is_empty() {
        unsafe {
            device.begin_command_buffer(
                cmd,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )?;
            let barriers: Vec<_> = images
                .iter()
                .map(|(_, img, _)| {
                    vk::ImageMemoryBarrier::default()
                        .old_layout(vk::ImageLayout::UNDEFINED)
                        .new_layout(vk::ImageLayout::GENERAL)
                        .image(*img)
                        .subresource_range(vk::ImageSubresourceRange {
                            aspect_mask: vk::ImageAspectFlags::COLOR,
                            base_mip_level: 0,
                            level_count: 1,
                            base_array_layer: 0,
                            layer_count: 1,
                        })
                        .dst_access_mask(vk::AccessFlags::SHADER_READ | vk::AccessFlags::SHADER_WRITE)
                })
                .collect();
            device.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &barriers,
            );
            device.end_command_buffer(cmd)?;
            let cmds = [cmd];
            device.queue_submit(queue, &[vk::SubmitInfo::default().command_buffers(&cmds)], fence)?;
            device.wait_for_fences(&[fence], true, u64::MAX)?;
        }
    }

    // Image contents: zero-filled unless --init gives texels.
    for (idx, img, _) in &images {
        let BindingSpec::StorageImage(w, h) = specs[*idx] else { unreachable!() };
        let mut full = vec![0u8; (w * h * 4) as usize];
        if let Some((_, b)) = inits.iter().rfind(|(i, _)| i == idx) {
            if b.len() > full.len() { return Err(anyhow!("init ({} B) exceeds image binding {idx}", b.len())); }
            full[..b.len()].copy_from_slice(b);
        }
        upload_image(&device, &mem_props, queue, cmd, fence, *img, w, h, &full)?;
    }

    let mut wall_ms = Vec::with_capacity(runs);
    let mut samples_ms = Vec::with_capacity(runs);
    let push_zeros = vec![0u8; push_bytes as usize];
    for iter in 0..(warmup + runs) {
        unsafe {
            device.reset_fences(&[fence])?;
            device.reset_command_buffer(cmd, vk::CommandBufferResetFlags::empty())?;
            device.begin_command_buffer(
                cmd,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )?;
            device.cmd_reset_query_pool(cmd, qpool, 0, 2);
            device.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::COMPUTE, pipeline);
            device.cmd_bind_descriptor_sets(
                cmd,
                vk::PipelineBindPoint::COMPUTE,
                layout,
                0,
                &[dset],
                &[],
            );
            if push_bytes > 0 {
                device.cmd_push_constants(
                    cmd,
                    layout,
                    vk::ShaderStageFlags::COMPUTE,
                    0,
                    &push_zeros,
                );
            }
            let all = [vk::MemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::MEMORY_WRITE)
                .dst_access_mask(vk::AccessFlags::MEMORY_READ | vk::AccessFlags::MEMORY_WRITE)];
            let full = |c| device.cmd_pipeline_barrier(c, vk::PipelineStageFlags::ALL_COMMANDS, vk::PipelineStageFlags::ALL_COMMANDS, vk::DependencyFlags::empty(), &all, &[], &[]);
            full(cmd);
            device.cmd_write_timestamp(cmd, vk::PipelineStageFlags::BOTTOM_OF_PIPE, qpool, 0);
            for b in 0..batches {
                device.cmd_dispatch(cmd, dispatch[0], dispatch[1], dispatch[2]);
                if b + 1 < batches {
                    let barrier = vk::MemoryBarrier::default()
                        .src_access_mask(vk::AccessFlags::SHADER_WRITE)
                        .dst_access_mask(vk::AccessFlags::SHADER_READ | vk::AccessFlags::SHADER_WRITE);
                    device.cmd_pipeline_barrier(
                        cmd,
                        vk::PipelineStageFlags::COMPUTE_SHADER,
                        vk::PipelineStageFlags::COMPUTE_SHADER,
                        vk::DependencyFlags::empty(),
                        &[barrier],
                        &[],
                        &[],
                    );
                }
            }
            // Without this barrier the end timestamp can land before the last dispatch finishes.
            full(cmd);
            device.cmd_write_timestamp(cmd, vk::PipelineStageFlags::BOTTOM_OF_PIPE, qpool, 1);
            device.end_command_buffer(cmd)?;
            let cmds = [cmd];
            let submit = [vk::SubmitInfo::default().command_buffers(&cmds)];
            let t0 = std::time::Instant::now();
            device.queue_submit(queue, &submit, fence)?;
            device.wait_for_fences(&[fence], true, u64::MAX)?;
            let wall = t0.elapsed().as_secs_f64() * 1e3;

            if iter >= warmup {
                let mut ts = [0u64; 2];
                device.get_query_pool_results(
                    qpool,
                    0,
                    &mut ts,
                    vk::QueryResultFlags::TYPE_64 | vk::QueryResultFlags::WAIT,
                )?;
                let ticks = ts[1].saturating_sub(ts[0]) as f64;
                let ms = ticks * (dev_info.timestamp_period_ns as f64) / 1e6;
                samples_ms.push(ms);
                wall_ms.push(wall);
            }
        }
    }

    wall_ms.sort_by(|a, b| a.total_cmp(b));
    samples_ms.sort_by(|a, b| a.total_cmp(b));
    let n = samples_ms.len();
    let median = samples_ms[n / 2];
    let mean = samples_ms.iter().sum::<f64>() / (n as f64);
    let var = if n > 1 {
        samples_ms.iter().map(|x| (x - mean) * (x - mean)).sum::<f64>() / ((n - 1) as f64)
    } else {
        0.0
    };
    let rsd_pct = if mean > 0.0 {
        (var.sqrt() / mean) * 100.0
    } else {
        0.0
    };
    let report = BenchReport {
        device: dev_info,
        spv: spv_path.display().to_string(),
        entry: entry_name.to_string(),
        dispatch,
        batches,
        runs,
        pipeline_executables: executables,
        batch_ms_min: samples_ms[0],
        batch_ms_p25: samples_ms[n / 4],
        batch_ms_median: median,
        batch_ms_p75: samples_ms[(3 * n) / 4],
        batch_ms_max: samples_ms[n - 1],
        batch_ms_mean: mean,
        batch_ms_rsd_pct: rsd_pct,
        wall_ms_min: wall_ms[0],
        wall_ms_median: wall_ms[wall_ms.len() / 2],
        per_dispatch_ms_median: median / (batches as f64),
    };
    println!("{}", serde_json::to_string_pretty(&report)?);

    unsafe {
        device.destroy_fence(fence, None);
        device.destroy_command_pool(cpool, None);
        device.destroy_query_pool(qpool, None);
        device.destroy_descriptor_pool(dpool, None);
        for (_, img, view) in images {
            device.destroy_image_view(view, None);
            device.destroy_image(img, None);
        }
        for (_, b, _, _) in buffers {
            device.destroy_buffer(b, None);
        }
        for m in memories {
            device.free_memory(m, None);
        }
        device.destroy_pipeline(pipeline, None);
        device.destroy_pipeline_layout(layout, None);
        device.destroy_descriptor_set_layout(dsl, None);
        device.destroy_shader_module(shader, None);
        device.destroy_device(None);
    }
    Ok(())
}

fn decode_hex(s: &str) -> Result<Vec<u8>> {
    let s = s.trim();
    if let Some(path) = s.strip_prefix('@') {
        return Ok(std::fs::read(path)?);
    }
    if s.len() % 2 != 0 {
        return Err(anyhow!("odd hex length"));
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).map_err(|e| anyhow!("{e}")))
        .collect()
}

fn create_buffer_with_flags(
    device: &ash::Device,
    mem_props: &vk::PhysicalDeviceMemoryProperties,
    size: u64,
    usage: vk::BufferUsageFlags,
    flags: vk::MemoryPropertyFlags,
    bda: bool,
) -> Result<(vk::Buffer, vk::DeviceMemory)> {
    let info = vk::BufferCreateInfo::default()
        .size(size)
        .usage(usage)
        .sharing_mode(vk::SharingMode::EXCLUSIVE);
    let buf = unsafe { device.create_buffer(&info, None)? };
    let req = unsafe { device.get_buffer_memory_requirements(buf) };
    let mem_type = (0..mem_props.memory_type_count)
        .find(|&i| {
            (req.memory_type_bits & (1 << i)) != 0
                && mem_props.memory_types[i as usize]
                    .property_flags
                    .contains(flags)
        })
        .ok_or_else(|| anyhow!("no memory type matching {flags:?}"))?;
    let mut alloc_flags = vk::MemoryAllocateFlagsInfo::default()
        .flags(vk::MemoryAllocateFlags::DEVICE_ADDRESS);
    let mut alloc = vk::MemoryAllocateInfo::default()
        .allocation_size(req.size)
        .memory_type_index(mem_type);
    if bda {
        alloc = alloc.push_next(&mut alloc_flags);
    }
    let mem = unsafe { device.allocate_memory(&alloc, None)? };
    unsafe { device.bind_buffer_memory(buf, mem, 0)? };
    Ok((buf, mem))
}

#[allow(clippy::too_many_arguments)]
fn upload_image(device: &ash::Device, mem_props: &vk::PhysicalDeviceMemoryProperties, queue: vk::Queue, cmd: vk::CommandBuffer,
    fence: vk::Fence, img: vk::Image, w: u32, h: u32, data: &[u8]) -> Result<()> {
    let n = data.len() as u64;
    let (sb, sm) = create_buffer_with_flags(device, mem_props, n, vk::BufferUsageFlags::TRANSFER_SRC,
        vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT, false)?;
    let region = [vk::BufferImageCopy::default()
        .image_subresource(vk::ImageSubresourceLayers { aspect_mask: vk::ImageAspectFlags::COLOR, mip_level: 0, base_array_layer: 0, layer_count: 1 })
        .image_extent(vk::Extent3D { width: w, height: h, depth: 1 })];
    unsafe {
        let ptr = device.map_memory(sm, 0, n, vk::MemoryMapFlags::empty())? as *mut u8;
        std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len());
        device.reset_fences(&[fence])?;
        device.begin_command_buffer(cmd, &vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT))?;
        let all = [vk::MemoryBarrier::default().src_access_mask(vk::AccessFlags::MEMORY_WRITE).dst_access_mask(vk::AccessFlags::MEMORY_READ | vk::AccessFlags::MEMORY_WRITE)];
        let bar = || device.cmd_pipeline_barrier(cmd, vk::PipelineStageFlags::ALL_COMMANDS, vk::PipelineStageFlags::ALL_COMMANDS | vk::PipelineStageFlags::HOST, vk::DependencyFlags::empty(), &all, &[], &[]);
        bar();
        device.cmd_copy_buffer_to_image(cmd, sb, img, vk::ImageLayout::GENERAL, &region);
        bar();
        device.end_command_buffer(cmd)?;
        device.queue_submit(queue, &[vk::SubmitInfo::default().command_buffers(&[cmd])], fence)?;
        device.wait_for_fences(&[fence], true, u64::MAX)?;
        device.unmap_memory(sm);
        device.destroy_buffer(sb, None);
        device.free_memory(sm, None);
    }
    Ok(())
}

fn create_storage_image(
    device: &ash::Device,
    mem_props: &vk::PhysicalDeviceMemoryProperties,
    w: u32,
    h: u32,
) -> Result<(vk::Image, vk::ImageView, vk::DeviceMemory)> {
    let info = vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .format(vk::Format::R8G8B8A8_UNORM)
        .extent(vk::Extent3D { width: w, height: h, depth: 1 })
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(vk::ImageTiling::OPTIMAL)
        .usage(vk::ImageUsageFlags::STORAGE | vk::ImageUsageFlags::TRANSFER_DST)
        .sharing_mode(vk::SharingMode::EXCLUSIVE)
        .initial_layout(vk::ImageLayout::UNDEFINED);
    let img = unsafe { device.create_image(&info, None)? };
    let req = unsafe { device.get_image_memory_requirements(img) };
    let mem_type = (0..mem_props.memory_type_count)
        .find(|&i| {
            (req.memory_type_bits & (1 << i)) != 0
                && mem_props.memory_types[i as usize]
                    .property_flags
                    .contains(vk::MemoryPropertyFlags::DEVICE_LOCAL)
        })
        .ok_or_else(|| anyhow!("no device-local memory type for image"))?;
    let alloc = vk::MemoryAllocateInfo::default()
        .allocation_size(req.size)
        .memory_type_index(mem_type);
    let mem = unsafe { device.allocate_memory(&alloc, None)? };
    unsafe { device.bind_image_memory(img, mem, 0)? };
    let view_info = vk::ImageViewCreateInfo::default()
        .image(img)
        .view_type(vk::ImageViewType::TYPE_2D)
        .format(vk::Format::R8G8B8A8_UNORM)
        .subresource_range(vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: 1,
        });
    let view = unsafe { device.create_image_view(&view_info, None)? };
    Ok((img, view, mem))
}

fn query_executables(
    instance: &ash::Instance,
    device: &ash::Device,
    pipeline: vk::Pipeline,
) -> Result<Vec<ExecInfo>> {
    let pep = ash::khr::pipeline_executable_properties::Device::new(instance, device);
    let p_info = vk::PipelineInfoKHR::default().pipeline(pipeline);
    let props = unsafe { pep.get_pipeline_executable_properties(&p_info)? };
    let mut out = Vec::with_capacity(props.len());
    for (idx, p) in props.iter().enumerate() {
        let name = unsafe { CStr::from_ptr(p.name.as_ptr()) }
            .to_string_lossy()
            .into_owned();
        let e_info = vk::PipelineExecutableInfoKHR::default()
            .pipeline(pipeline)
            .executable_index(idx as u32);
        let raw_stats = unsafe { pep.get_pipeline_executable_statistics(&e_info)? };
        let stats = raw_stats
            .iter()
            .map(|s| {
                let sname = unsafe { CStr::from_ptr(s.name.as_ptr()) }
                    .to_string_lossy()
                    .into_owned();
                let desc = unsafe { CStr::from_ptr(s.description.as_ptr()) }
                    .to_string_lossy()
                    .into_owned();
                let val = unsafe {
                    match s.format {
                        vk::PipelineExecutableStatisticFormatKHR::BOOL32 => {
                            format!("{}", s.value.b32 != 0)
                        }
                        vk::PipelineExecutableStatisticFormatKHR::INT64 => {
                            format!("{}", s.value.i64)
                        }
                        vk::PipelineExecutableStatisticFormatKHR::UINT64 => {
                            format!("{}", s.value.u64)
                        }
                        vk::PipelineExecutableStatisticFormatKHR::FLOAT64 => {
                            format!("{}", s.value.f64)
                        }
                        _ => "unknown".to_string(),
                    }
                };
                ExecStat {
                    name: sname,
                    description: desc,
                    value: val,
                }
            })
            .collect();
        out.push(ExecInfo {
            name,
            subgroup_size: p.subgroup_size,
            stats,
        });
    }
    Ok(out)
}
