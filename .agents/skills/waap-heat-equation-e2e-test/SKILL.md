---
name: waap-heat-equation-e2e-test
description: Use when end-to-end testing waap by planning, implementing, and verifying a 2D heat equation finite-difference program.
---

# Heat Equation E2E

This skill describes an end-to-end waap test by making a simple 2D heat equation simulator.

## Steps

1. Create a new repository in a temporary directory.
2. Write a spec for a 2D heat equation simulator using a finite difference method.
3. Use the waap skill to create a ticket to write the implementation tickets based on the spec.
4. Run a waap planner agent for that ticket.
5. Repeatedly run waap developer agents for unblocked pending tickets.
6. While the visualization developer is running, steer it to write the final ASCII-art visualization to `final-heatmap.txt` and commit it.
7. After that turn completes, record the developer's session ID. Send a follow-up prompt to the same agent: “Move the heat source to a different edge and rerun the simulation. Keep the original setup as the default and commit the new visualization as `moved-heatmap.txt`.”
8. Verify that the follow-up completes with the same session ID. Run both configurations and check that their visualizations differ, match the corresponding committed heatmaps, and pass numerical verification.

## Runtime Prerequisites

Use a `waap` binary on `PATH`. When testing an uninstalled local checkout, prepend the checkout's target directory before running commands in the temporary repository:

```sh
export PATH="/path/to/waap/target/debug:$PATH"
```

Set a private runtime directory for steering:

```sh
export XDG_RUNTIME_DIR=$(mktemp -d /tmp/waap-runtime.XXXXXX)
```

## Test Repository Setup

Create all test files under a temporary directory.

```sh
tmpdir=$(mktemp -d)
cd "$tmpdir"
git init
mkdir -p specs
```

Write `specs/spec.md` with these requirements:

```markdown
# 2D Heat Equation Simulator

Build a small command-line program that simulates the 2D heat equation on a square grid using an explicit finite difference method.

## Requirements

1. The program must be runnable.
2. Use a square grid of at least 20 by 20 cells.
3. Initialize the grid with a hot spot on one edge, rest cool.
4. Advance the system until stable.
5. Use a stable explicit finite difference update for the 2D heat equation.
6. Print or write a final summary containing at least the center temperature, edge temperatures, minimum temperature, maximum temperature, and average temperature.
7. Include a test or verification command that checks the simulation result is plausible.
8. Include a visualization mode that writes an ASCII-art style grid in the terminal.

## Acceptance Criteria

1. The program runs without errors.
2. The final center temperature is higher than its initial temperature.
3. The minimum temperature is non-negative.
4. The maximum temperature does not exceed the initial hot spot temperature.
5. The verification command exits successfully.
```

## Success Criteria

The end-to-end run succeeds only when:

1. `waap check` passes.
2. All waap tickets and agents are marked as completed.
3. The generated heat equation program runs.
4. The verification command passes.
5. Steering is accepted and the committed `final-heatmap.txt` matches the program's final visualization.
6. The follow-up completes with the same session ID and produces a different, reproducible heatmap with the source on a different edge.
7. The result is documented with the temporary repository path and commands used.

If any step fails, fix the workflow or generated project and rerun from the failed step until the program is verified.
