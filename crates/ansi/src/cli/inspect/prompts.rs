//! Renders `ansi show prompts` and `ansi show diff` in text and JSON formats.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::io::{self, Write as _};

use ansi_frontend::{
    DiffRowStatus, OfflineRecompileDiff, Projection, PromptGraph, PromptStep, StepDiff,
    diff_prompt_steps, recompile_step_with_instructions,
};
use serde_json::{Value, json};

use crate::cli::inspect::{ShowDiffArgs, ShowTurnArgs, select_turn};
use crate::cli::{CliError, io_error, session_backend_error, usage_error};
use crate::ui::OutputStyle;

const GREEN: &str = "\x1b[32m";
const BLUE: &str = "\x1b[34m";
const RED: &str = "\x1b[31m";
const YELLOW: &str = "\x1b[33m";
const DIM: &str = "\x1b[2m";
const BOLD: &str = "\x1b[1m";
const RESET: &str = "\x1b[0m";

const MAX_INLINE_COMPONENTS: usize = 10;
const MAX_INLINE_PREFIX: usize = 3;
const MAX_INLINE_TAIL: usize = 4;
const MAX_OFFLINE_DISPLAY_ROWS: usize = 5;

pub(super) fn run_show_prompts(
    projection: &Projection<'_>,
    session: &str,
    args: &ShowTurnArgs,
) -> Result<u8, CliError> {
    let number =
        select_turn(projection, session, args.turn, true)?.expect("prompts always selects a turn");
    let Some(graph) = projection
        .prompt_graph(session, number)
        .map_err(session_backend_error)?
    else {
        return Err(usage_error(format!(
            "turn {number} has no recorded prompts"
        )));
    };
    let mut stdout = io::stdout().lock();
    if args.json {
        let value = prompts_json(session, &graph);
        writeln!(
            stdout,
            "{}",
            serde_json::to_string(&value).map_err(io_error)?
        )?;
        return Ok(0);
    }
    let styled = OutputStyle::detect(&io::stdout()) == OutputStyle::Ansi;
    write!(stdout, "{}", format_prompt_graph(&graph, styled))?;
    Ok(0)
}

pub(super) fn run_show_diff(
    projection: &Projection<'_>,
    session: &str,
    args: &ShowDiffArgs,
) -> Result<u8, CliError> {
    let number =
        select_turn(projection, session, args.turn, true)?.expect("diff always selects a turn");
    let Some(graph) = projection
        .prompt_graph(session, number)
        .map_err(session_backend_error)?
    else {
        return Err(usage_error(format!(
            "turn {number} has no recorded prompts"
        )));
    };
    let styled = OutputStyle::detect(&io::stdout()) == OutputStyle::Ansi;
    let mut stdout = io::stdout().lock();

    if let Some(path) = &args.instructions {
        let step_num = args.step.unwrap_or(graph.steps.len());
        let step = select_step(&graph.steps, step_num)?;
        let instructions = std::fs::read_to_string(path).map_err(|error| {
            io_error(format!(
                "could not read instructions {}: {error}",
                path.display()
            ))
        })?;
        let diff =
            recompile_step_with_instructions(step, &instructions).map_err(session_backend_error)?;
        if args.json {
            let value = json!({
                "session": session,
                "turn": graph.turn,
                "mode": "offline_recompile",
                "instructions_path": path.display().to_string(),
                "diff": diff,
            });
            writeln!(
                stdout,
                "{}",
                serde_json::to_string(&value).map_err(io_error)?
            )?;
            return Ok(0);
        }
        write!(stdout, "{}", format_offline_diff(&diff, styled))?;
        return Ok(0);
    }

    if args.step.is_some() {
        return Err(usage_error(
            "--step requires --instructions PATH (use --steps A B to compare two recorded steps)",
        ));
    }

    let (left_num, right_num) = match &args.steps {
        Some(pair) if pair.len() == 2 => (pair[0], pair[1]),
        Some(_) => return Err(usage_error("--steps expects two 1-based step numbers")),
        None => {
            if graph.steps.len() < 2 {
                return Err(usage_error(format!(
                    "turn {number} has only {} recorded prompt step; pass --instructions PATH to diff offline",
                    graph.steps.len()
                )));
            }
            (graph.steps.len() - 1, graph.steps.len())
        }
    };
    let left = select_step(&graph.steps, left_num)?;
    let right = select_step(&graph.steps, right_num)?;
    let diff = diff_prompt_steps(left, right);
    if args.json {
        let value = json!({
            "session": session,
            "turn": graph.turn,
            "mode": "steps",
            "diff": diff,
        });
        writeln!(
            stdout,
            "{}",
            serde_json::to_string(&value).map_err(io_error)?
        )?;
        return Ok(0);
    }
    write!(stdout, "{}", format_step_diff(&diff, styled))?;
    Ok(0)
}

fn select_step(steps: &[PromptStep], number: usize) -> Result<&PromptStep, CliError> {
    if number == 0 || number > steps.len() {
        return Err(usage_error(format!(
            "step {number} does not exist (turn has {} step{})",
            steps.len(),
            if steps.len() == 1 { "" } else { "s" }
        )));
    }
    Ok(&steps[number - 1])
}

fn prompts_json(session: &str, graph: &PromptGraph) -> Value {
    let unique: HashSet<&str> = graph
        .steps
        .iter()
        .flat_map(|s| s.components.iter().map(|c| c.object_id.as_str()))
        .collect();
    let steps: Vec<Value> = graph
        .steps
        .iter()
        .map(|s| {
            let components: Vec<Value> = s
                .components
                .iter()
                .enumerate()
                .map(|(index, c)| {
                    json!({
                        "index": index,
                        "object_id": c.object_id,
                        "kind": c.kind,
                    })
                })
                .collect();
            let component_object_ids: Vec<&str> =
                s.components.iter().map(|c| c.object_id.as_str()).collect();
            json!({
                "step": s.step,
                "cursor": s.cursor,
                "prompt_object_id": s.prompt_object_id,
                "payload_address": s.payload_address,
                "component_object_ids": component_object_ids,
                "components": components,
            })
        })
        .collect();
    json!({
        "session": session,
        "turn": graph.turn,
        "step_count": graph.steps.len(),
        "unique_components": unique.len(),
        "steps": steps,
    })
}

fn format_prompt_graph(graph: &PromptGraph, styled: bool) -> String {
    let mut out = String::new();
    let (g, b, y, d, bold, r) = if styled {
        (GREEN, BLUE, YELLOW, DIM, BOLD, RESET)
    } else {
        ("", "", "", "", "", "")
    };

    let unique: HashSet<&str> = graph
        .steps
        .iter()
        .flat_map(|s| s.components.iter().map(|c| c.object_id.as_str()))
        .collect();
    let total_steps = graph.steps.len();
    let step_word = if total_steps == 1 { "step" } else { "steps" };

    let _ = writeln!(
        out,
        "{bold}Prompt Merkle DAG{r} {d}({total_steps} {step_word} · {} unique objects · 0 duplicated){r}",
        unique.len()
    );
    if styled {
        let _ = writeln!(
            out,
            "{d}step │ prompt_root │ component_object_ids  ({g}green{d} = shared, {b}blue{d} = new leaf){r}"
        );
    } else {
        let _ = writeln!(
            out,
            "step │ prompt_root │ component_object_ids  (* = new leaf)"
        );
    }
    let _ = writeln!(
        out,
        "{d}─────┼─────────────┼──────────────────────────────────────────────────────────────────{r}"
    );

    let mut seen: HashSet<&str> = HashSet::new();
    let mut reuse_counts: HashMap<&str, usize> = HashMap::new();
    for step in &graph.steps {
        for component in &step.components {
            *reuse_counts
                .entry(component.object_id.as_str())
                .or_insert(0) += 1;
        }
        let mut cells = Vec::new();
        let len = step.components.len();
        if len <= MAX_INLINE_COMPONENTS {
            for component in &step.components {
                let short = short_hash(&component.object_id, 7);
                let is_reused = seen.contains(component.object_id.as_str());
                cells.push(format_component_cell(short, is_reused, styled));
            }
        } else {
            for component in &step.components[..MAX_INLINE_PREFIX] {
                let short = short_hash(&component.object_id, 7);
                let is_reused = seen.contains(component.object_id.as_str());
                cells.push(format_component_cell(short, is_reused, styled));
            }
            cells.push(format!("{d}…{r}"));
            for component in &step.components[len - MAX_INLINE_TAIL..] {
                let short = short_hash(&component.object_id, 7);
                let is_reused = seen.contains(component.object_id.as_str());
                cells.push(format_component_cell(short, is_reused, styled));
            }
        }
        for component in &step.components {
            seen.insert(component.object_id.as_str());
        }
        let _ = writeln!(
            out,
            "{d}{:>4} │{r} {y}{}{r} {d}│{r} {}",
            step.step,
            short_hash(&step.prompt_object_id, 11),
            cells.join(" ")
        );
    }

    let _ = writeln!(
        out,
        "{d}─────┴─────────────┴──────────────────────────────────────────────────────────────────{r}"
    );
    if let Some(first) = graph.steps.first() {
        for (index, component) in first.components.iter().take(3).enumerate() {
            let count = reuse_counts
                .get(component.object_id.as_str())
                .copied()
                .unwrap_or(1);
            let sharing = if total_steps > 1 && count == total_steps {
                format!("same b3: address on all {total_steps} steps")
            } else {
                format!("present in {count}/{total_steps} {step_word}")
            };
            let _ = writeln!(
                out,
                "  {d}[{index}]{r} {g}{}…{r}  {:<20} {d}· {sharing}{r}",
                short_hash(&component.object_id, 15),
                component.kind
            );
        }
    }
    out
}

fn format_component_cell(short: &str, reused: bool, styled: bool) -> String {
    if styled {
        if reused {
            format!("{GREEN}{short}{RESET}")
        } else {
            format!("{BLUE}{short}{RESET}")
        }
    } else if reused {
        short.to_owned()
    } else {
        format!("{short}*")
    }
}

fn format_step_diff(diff: &StepDiff, styled: bool) -> String {
    let mut out = String::new();
    let (g, b, red, d, bold, r) = if styled {
        (GREEN, BLUE, RED, DIM, BOLD, RESET)
    } else {
        ("", "", "", "", "", "")
    };

    let _ = writeln!(
        out,
        "{bold}KV-Cache Prefix Diff{r} {d}· step {} ({}) vs step {} ({}){r}",
        diff.left_step,
        short_hash(&diff.left_prompt_id, 11),
        diff.right_step,
        short_hash(&diff.right_prompt_id, 11),
    );
    let left_header = format!("step {}", diff.left_step);
    let right_header = format!("step {}", diff.right_step);
    let _ = writeln!(
        out,
        "{d}  idx │ kind                │ {left_header:<13} │ {right_header:<13} │ status{r}"
    );
    let _ = writeln!(
        out,
        "{d}  ────┼─────────────────────┼───────────────┼───────────────┼──────────────────────{r}"
    );

    for row in &diff.rows {
        let left_cell = row
            .left_id
            .as_deref()
            .map(|id| format!("{}…", short_hash(id, 11)))
            .unwrap_or_else(|| "—".to_owned());
        let right_cell = row
            .right_id
            .as_deref()
            .map(|id| format!("{}…", short_hash(id, 11)))
            .unwrap_or_else(|| "—".to_owned());
        match row.status {
            DiffRowStatus::CacheHitPrefix => {
                let _ = writeln!(
                    out,
                    "  {d}{:>3} │{r} {:<19} {d}│{r} {g}{left_cell:<13}{r} {d}│{r} {g}{right_cell:<13}{r} {d}│{r} {g}[CACHE HIT PREFIX]{r}",
                    row.index, row.kind
                );
            }
            DiffRowStatus::NewLeaf => {
                let _ = writeln!(
                    out,
                    "  {d}{:>3} │{r} {:<19} {d}│{r} {left_cell:<13} {d}│{r} {b}{right_cell:<13}{r} {d}│{r} {b}[NEW LEAF]{r}",
                    row.index, row.kind
                );
            }
            DiffRowStatus::PrefixInvalidated => {
                let _ = writeln!(
                    out,
                    "  {d}{:>3} │{r} {:<19} {d}│{r} {left_cell:<13} {d}│{r} {red}{bold}{right_cell:<13}{r} {d}│{r} {red}{bold}[PREFIX INVALIDATED]{r}",
                    row.index, row.kind
                );
            }
            DiffRowStatus::InvalidatedDownstream => {
                let _ = writeln!(
                    out,
                    "  {d}{:>3} │{r} {:<19} {d}│{r} {d}{left_cell:<13} │ {right_cell:<13} │ invalidated downstream{r}",
                    row.index, row.kind
                );
            }
            DiffRowStatus::Removed => {
                let _ = writeln!(
                    out,
                    "  {d}{:>3} │{r} {:<19} {d}│{r} {red}{left_cell:<13}{r} {d}│{r} {right_cell:<13} {d}│{r} {red}[REMOVED]{r}",
                    row.index, row.kind
                );
            }
        }
    }

    let _ = writeln!(out);
    match &diff.invalidated_at {
        None => {
            let _ = writeln!(
                out,
                "{g}{bold}✓ {}/{} prefix components identical — KV cache hit guaranteed before HTTP{r}",
                diff.shared_prefix_len, diff.left_total
            );
        }
        Some((index, kind)) => {
            let _ = writeln!(
                out,
                "{red}{bold}✗ Prefix invalidated at index {index} ({kind}) — {}/{} prefix components matched{r}",
                diff.shared_prefix_len, diff.left_total
            );
        }
    }
    out
}

fn format_offline_diff(diff: &OfflineRecompileDiff, styled: bool) -> String {
    let mut out = String::new();
    let (g, red, y, d, bold, r) = if styled {
        (GREEN, RED, YELLOW, DIM, BOLD, RESET)
    } else {
        ("", "", "", "", "", "")
    };
    let elapsed_ms = diff.elapsed_micros as f64 / 1000.0;
    let changed = diff.recorded_prompt_id != diff.recompiled_prompt_id;
    let target_color = if changed { red } else { g };

    let _ = writeln!(
        out,
        "{bold}Offline Recompile{r} {d}· step {} in {elapsed_ms:.2} ms (0 HTTP calls · $0.00){r}",
        diff.step
    );
    let _ = writeln!(
        out,
        "  {d}prompt_object_id:{r} {y}{}…{r} → {target_color}{}…{r}",
        short_hash(&diff.recorded_prompt_id, 11),
        short_hash(&diff.recompiled_prompt_id, 11),
    );
    let _ = writeln!(
        out,
        "{d}  idx │ kind                │ recorded      │ recompiled    │ status{r}"
    );
    let _ = writeln!(
        out,
        "{d}  ────┼─────────────────────┼───────────────┼───────────────┼──────────────────────{r}"
    );

    let limit = diff.rows.len().min(MAX_OFFLINE_DISPLAY_ROWS);
    for row in &diff.rows[..limit] {
        let left_cell = row
            .left_id
            .as_deref()
            .map(|id| format!("{}…", short_hash(id, 11)))
            .unwrap_or_else(|| "—".to_owned());
        let right_cell = row
            .right_id
            .as_deref()
            .map(|id| format!("{}…", short_hash(id, 11)))
            .unwrap_or_else(|| "—".to_owned());
        match row.status {
            DiffRowStatus::PrefixInvalidated => {
                let _ = writeln!(
                    out,
                    "  {d}{:>3} │{r} {:<19} {d}│{r} {left_cell:<13} {d}│{r} {red}{bold}{right_cell:<13}{r} {d}│{r} {red}{bold}[PREFIX INVALIDATED]{r}",
                    row.index, row.kind
                );
            }
            DiffRowStatus::InvalidatedDownstream => {
                let _ = writeln!(
                    out,
                    "  {d}{:>3} │{r} {:<19} {d}│{r} {d}{left_cell:<13} │ {right_cell:<13} │ invalidated downstream{r}",
                    row.index, row.kind
                );
            }
            DiffRowStatus::CacheHitPrefix => {
                let _ = writeln!(
                    out,
                    "  {d}{:>3} │{r} {:<19} {d}│{r} {g}{left_cell:<13}{r} {d}│{r} {g}{right_cell:<13}{r} {d}│{r} {g}[CACHE HIT PREFIX]{r}",
                    row.index, row.kind
                );
            }
            DiffRowStatus::NewLeaf | DiffRowStatus::Removed => {
                let _ = writeln!(
                    out,
                    "  {d}{:>3} │{r} {:<19} {d}│{r} {left_cell:<13} {d}│{r} {right_cell:<13} {d}│{r} changed",
                    row.index, row.kind
                );
            }
        }
    }

    let _ = writeln!(out);
    match &diff.invalidated_at {
        Some((index, kind)) => {
            let _ = writeln!(
                out,
                "{red}{bold}✗ Prefix invalidated at index {index} ({kind}) — caught offline in {elapsed_ms:.2} ms{r}"
            );
        }
        None => {
            let _ = writeln!(
                out,
                "{g}{bold}✓ Prefix identical — no invalidation ({elapsed_ms:.2} ms){r}"
            );
        }
    }
    out
}

fn short_hash(id: &str, chars: usize) -> &str {
    match id.char_indices().nth(chars) {
        Some((byte_idx, _)) => &id[..byte_idx],
        None => id,
    }
}
