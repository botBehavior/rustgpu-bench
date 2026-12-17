//! wgpu 31 made `ShaderModuleDescriptorPassthrough::entry_points` load-bearing:
//! wgpu-core records the listed names and rejects any pipeline whose
//! `entry_point` is not among them. rust-gpu emits one module holding every
//! entry point, so we read the `OpEntryPoint` names out of the SPIR-V itself
//! instead of keeping a hand-written list that can drift from the shader crate.

use std::borrow::Cow;

const SPIRV_MAGIC: u32 = 0x0723_0203;
const OP_ENTRY_POINT: u32 = 15;
const HEADER_WORDS: usize = 5;

/// Names of every `OpEntryPoint` in a SPIR-V module, in declaration order.
pub fn entry_point_names(words: &[u32]) -> Vec<String> {
    assert!(
        words.len() >= HEADER_WORDS && words[0] == SPIRV_MAGIC,
        "not a little-endian SPIR-V module"
    );
    let mut names = Vec::new();
    let mut i = HEADER_WORDS;
    while i < words.len() {
        let word_count = (words[i] >> 16) as usize;
        let opcode = words[i] & 0xffff;
        assert!(
            word_count > 0 && i + word_count <= words.len(),
            "truncated SPIR-V"
        );
        if opcode == OP_ENTRY_POINT {
            // word 1: execution model, word 2: function id, word 3..: name (NUL-terminated UTF-8)
            let bytes: Vec<u8> = words[i + 3..i + word_count]
                .iter()
                .flat_map(|w| w.to_le_bytes())
                .take_while(|&b| b != 0)
                .collect();
            names.push(String::from_utf8(bytes).expect("entry point name is not UTF-8"));
        }
        i += word_count;
    }
    names
}

/// Create a passthrough shader module from SPIR-V bytes, declaring all of its
/// entry points. Requires `Features::PASSTHROUGH_SHADERS`.
///
/// # Safety
/// Same contract as [`wgpu::Device::create_shader_module_passthrough`]: the
/// SPIR-V must be valid for the device, and wgpu performs no validation or
/// runtime-check injection on it.
pub unsafe fn create(device: &wgpu::Device, label: Option<&str>, spv: &[u8]) -> wgpu::ShaderModule {
    let words = wgpu::util::make_spirv_raw(spv);
    let entry_points: Vec<wgpu::PassthroughShaderEntryPoint> = entry_point_names(&words)
        .into_iter()
        .map(|name| wgpu::PassthroughShaderEntryPoint {
            name: Cow::Owned(name),
            // Only read by the Metal backend; the SPIR-V carries its own LocalSize.
            workgroup_size: (0, 0, 0),
        })
        .collect();
    unsafe {
        device.create_shader_module_passthrough(wgpu::ShaderModuleDescriptorPassthrough {
            label,
            entry_points: Cow::Owned(entry_points),
            spirv: Some(words),
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn string_words(s: &str) -> Vec<u32> {
        let mut b = s.as_bytes().to_vec();
        b.push(0);
        while b.len() % 4 != 0 {
            b.push(0);
        }
        b.chunks(4)
            .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect()
    }

    fn entry(model: u32, id: u32, name: &str) -> Vec<u32> {
        let s = string_words(name);
        let mut v = vec![((3 + s.len() as u32) << 16) | OP_ENTRY_POINT, model, id];
        v.extend(s);
        v
    }

    #[test]
    fn reads_every_entry_point() {
        let mut m = vec![SPIRV_MAGIC, 0x0001_0300, 0, 100, 0];
        m.extend([(2 << 16) | 17, 1]); // OpCapability Shader
        m.extend(entry(5, 4, "render_cs"));
        m.extend(entry(5, 9, "matmul_unchecked_cs")); // name length a multiple of 4 + NUL
        m.extend(entry(5, 12, "abcd"));
        assert_eq!(
            entry_point_names(&m),
            ["render_cs", "matmul_unchecked_cs", "abcd"]
        );
    }
}
