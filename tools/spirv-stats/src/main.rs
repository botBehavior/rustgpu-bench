//! Per-entry-point opcode & structural CFG statistics for a SPIR-V module.
//! Usage: spirv-stats [--json] <module.spv> [entry-name]

use rspirv::spirv::Op;
use serde::Serialize;
use std::collections::HashMap;
use std::io::{self, Write};

#[derive(Serialize)]
struct ModuleReport {
    path: String,
    bytes: usize,
    functions: usize,
    instructions: usize,
    blocks: usize,
    capabilities: Vec<String>,
    entries: Vec<FunctionReport>,
}

#[derive(Serialize)]
struct FunctionReport {
    name: String,
    execution_model: Option<String>,
    instructions: usize,
    blocks: usize,
    phi_nodes: usize,
    branches: usize,
    cond_branches: usize,
    switches: usize,
    selection_merges: usize,
    loop_merges: usize,
    access_chains: usize,
    loads: usize,
    stores: usize,
    variables: usize,
    fn_variables: usize,
    function_calls: usize,
    ext_insts: usize,
    phi_per_block: f64,
    top_opcodes: Vec<(String, usize)>,
}

fn main() {
    let mut json_mode = false;
    let mut positional = Vec::new();
    for arg in std::env::args().skip(1) {
        if arg == "--json" {
            json_mode = true;
        } else {
            positional.push(arg);
        }
    }
    let path = positional
        .first()
        .cloned()
        .expect("usage: spirv-stats [--json] <module.spv> [entry]");
    let only = positional.get(1).cloned();

    let bytes = std::fs::read(&path).expect("read");
    let module = rspirv::dr::load_bytes(&bytes).expect("parse SPIR-V");

    let entries: HashMap<u32, (String, String)> = module
        .entry_points
        .iter()
        .map(|inst| {
            let model = match inst.operands[0] {
                rspirv::dr::Operand::ExecutionModel(m) => format!("{m:?}"),
                _ => "Unknown".to_string(),
            };
            let id = match inst.operands[1] {
                rspirv::dr::Operand::IdRef(id) => id,
                _ => unreachable!(),
            };
            let name = match &inst.operands[2] {
                rspirv::dr::Operand::LiteralString(s) => s.clone(),
                _ => unreachable!(),
            };
            (id, (name, model))
        })
        .collect();

    let capabilities: Vec<String> = module
        .capabilities
        .iter()
        .filter_map(|inst| match inst.operands.first() {
            Some(rspirv::dr::Operand::Capability(c)) => Some(format!("{c:?}")),
            _ => None,
        })
        .collect();

    let module_total: usize = module
        .functions
        .iter()
        .flat_map(|f| &f.blocks)
        .map(|b| b.instructions.len())
        .sum();
    let module_blocks: usize = module.functions.iter().map(|f| f.blocks.len()).sum();

    let mut fn_reports = Vec::new();
    for f in &module.functions {
        let id = f.def_id().unwrap();
        let (name, execution_model) = match entries.get(&id) {
            Some((n, m)) => (n.clone(), Some(m.clone())),
            None => (format!("fn%{id}"), None),
        };
        if let Some(filter) = &only {
            if &name != filter {
                continue;
            }
        }
        let mut hist: HashMap<String, usize> = HashMap::new();
        let mut total = 0usize;
        let mut blocks = 0usize;
        let mut phi_nodes = 0usize;
        let mut branches = 0usize;
        let mut cond_branches = 0usize;
        let mut switches = 0usize;
        let mut selection_merges = 0usize;
        let mut loop_merges = 0usize;
        let mut access_chains = 0usize;
        let mut loads = 0usize;
        let mut stores = 0usize;
        let mut variables = 0usize;
        let mut fn_variables = 0usize;
        let mut function_calls = 0usize;
        let mut ext_insts = 0usize;

        for block in &f.blocks {
            blocks += 1;
            for inst in &block.instructions {
                let op = inst.class.opcode;
                *hist.entry(format!("{op:?}")).or_default() += 1;
                total += 1;
                match op {
                    Op::Phi => phi_nodes += 1,
                    Op::Branch => branches += 1,
                    Op::BranchConditional => cond_branches += 1,
                    Op::Switch => switches += 1,
                    Op::SelectionMerge => selection_merges += 1,
                    Op::LoopMerge => loop_merges += 1,
                    Op::AccessChain | Op::InBoundsAccessChain => access_chains += 1,
                    Op::Load => loads += 1,
                    Op::Store => stores += 1,
                    Op::Variable => {
                        variables += 1;
                        if matches!(
                            inst.operands.first(),
                            Some(rspirv::dr::Operand::StorageClass(
                                rspirv::spirv::StorageClass::Function
                            ))
                        ) {
                            fn_variables += 1;
                        }
                    }
                    Op::FunctionCall => function_calls += 1,
                    Op::ExtInst => ext_insts += 1,
                    _ => {}
                }
            }
        }
        let mut sorted: Vec<_> = hist.into_iter().collect();
        sorted.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        sorted.truncate(25);
        let phi_per_block = if blocks > 0 {
            phi_nodes as f64 / blocks as f64
        } else {
            0.0
        };
        fn_reports.push(FunctionReport {
            name,
            execution_model,
            instructions: total,
            blocks,
            phi_nodes,
            branches,
            cond_branches,
            switches,
            selection_merges,
            loop_merges,
            access_chains,
            loads,
            stores,
            variables,
            fn_variables,
            function_calls,
            ext_insts,
            phi_per_block,
            top_opcodes: sorted,
        });
    }

    let report = ModuleReport {
        path,
        bytes: bytes.len(),
        functions: module.functions.len(),
        instructions: module_total,
        blocks: module_blocks,
        capabilities,
        entries: fn_reports,
    };

    let mut out = io::BufWriter::new(io::stdout().lock());
    let res = if json_mode {
        serde_json::to_writer_pretty(&mut out, &report).and_then(|()| {
            writeln!(out).map_err(serde_json::Error::io)
        })
    } else {
        write_text(&mut out, &report).map_err(serde_json::Error::io)
    };
    if let Err(e) = res {
        if !e.is_io() {
            panic!("output error: {e}");
        }
    }
}

fn write_text(out: &mut impl Write, r: &ModuleReport) -> io::Result<()> {
    writeln!(
        out,
        "module: {} ({} bytes, {} functions, {} instructions, {} blocks total)",
        r.path, r.bytes, r.functions, r.instructions, r.blocks
    )?;
    for f in &r.entries {
        writeln!(
            out,
            "\n== {}: {} instructions, {} blocks, {} Phi ({:.2}/blk), {} fn_var, {} cond_br, {} sel_merge, {} loop_merge, {} calls ==",
            f.name,
            f.instructions,
            f.blocks,
            f.phi_nodes,
            f.phi_per_block,
            f.fn_variables,
            f.cond_branches,
            f.selection_merges,
            f.loop_merges,
            f.function_calls
        )?;
        for (op, n) in &f.top_opcodes {
            writeln!(out, "  {n:6}  {op}")?;
        }
    }
    Ok(())
}
