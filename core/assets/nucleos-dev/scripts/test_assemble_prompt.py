#!/usr/bin/env python3
"""Tests for assemble_prompt.py against a throwaway project laid out like a materialized bundle.

    python test_assemble_prompt.py -v
"""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
BUNDLE = HERE.parent
SCRIPT = HERE / "assemble_prompt.py"

MEMORY = """# Memory

## Topic vocabulary

```
workflow dispatch
```

```
old-tag -> workflow
```

## Entries
- 2026-01-01 [workflow] first entry
- 2026-01-02 [workflow] second entry
- 2026-01-03 [dispatch] third entry
"""


class AssemblePrompt(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        tmp = Path(self._tmp.name)
        self.root, self.state = tmp / "project", tmp / "state"
        wf = self.root / ".nucleos" / "workflow"
        wf.mkdir(parents=True)
        self.state.mkdir()
        shutil.copy(BUNDLE / ".nucleos" / "workflow" / "prompt-contract.yaml", wf)
        shutil.copytree(BUNDLE / ".nucleos" / "workflow" / "packets", wf / "packets")
        for skill in ("executor", "planner"):
            shutil.copytree(BUNDLE / ".claude" / "skills" / skill, self.root / ".claude" / "skills" / skill)
        (wf / "project.json").write_text(
            json.dumps({"id": "t", "state_dir": str(self.state), "bundle_dir": str(BUNDLE)}), encoding="utf-8")
        (self.state / "memory.md").write_text(MEMORY, encoding="utf-8")
        (self.state / "project.yaml").write_text("project_name: demo\n", encoding="utf-8")
        self.objective = tmp / "objective.md"
        self.objective.write_text("Do the thing.\n", encoding="utf-8")

    def run_script(self, *extra, phase="execute", slug="t1"):
        env = {**os.environ, "NUCLEOS_PROJECT_ROOT": str(self.root)}
        return subprocess.run(
            [sys.executable, str(SCRIPT), "--phase", phase, "--slug", slug, "--objective", str(self.objective),
             *extra], capture_output=True, text=True, env=env)

    def test_execute_archive_and_manifest_land_in_the_state_dir(self):
        r = self.run_script("--packet", ".nucleos/workflow/packets/execute.md", "--memory-tags", "workflow")
        self.assertEqual(r.returncode, 0, r.stderr)
        archive = self.state / "prompts" / "t1-execute-1.md"
        self.assertTrue(archive.is_file())
        manifest = json.loads(archive.with_suffix(".manifest.json").read_text(encoding="utf-8"))
        self.assertEqual(manifest["memory_lines"], 2)
        self.assertEqual(manifest["memory_tags"], ["workflow"])
        self.assertIn("memory_slice", manifest["prompt_sections"])
        self.assertIn("mcp__nucleos__record", r.stdout)
        self.assertNotIn("." + "ai/", r.stdout)

    def test_execute_dispatch_names_the_model_from_models_yaml(self):
        # Without `model=` the spawn inherits the controller's session model, not `execute.model`.
        args = ("--packet", ".nucleos/workflow/packets/execute.md", "--memory-tags", "workflow")
        (self.state / "models.yaml").write_text(
            "session: {tool: claude, model: claude-opus-5-5}\n"
            "execute: {tool: claude, model: claude-sonnet-5-5, mode: agent}\n", encoding="utf-8")
        r = self.run_script(*args)
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertIn("subagent_type=wf-executor, model=sonnet)", r.stdout)

    def test_dispatch_without_models_yaml_names_no_model(self):
        r = self.run_script("--packet", ".nucleos/workflow/packets/execute.md", "--memory-tags", "workflow")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertIn("subagent_type=wf-executor)", r.stdout)

    def test_a_tag_outside_the_vocabulary_stops(self):
        r = self.run_script("--packet", ".nucleos/workflow/packets/execute.md", "--memory-tags", "nope")
        self.assertEqual(r.returncode, 2)
        self.assertIn("unknown memory tag", r.stderr)
        self.assertFalse((self.state / "prompts").exists())

    def test_a_legacy_tag_is_accepted(self):
        r = self.run_script("--packet", ".nucleos/workflow/packets/execute.md", "--memory-tags", "old-tag")
        self.assertEqual(r.returncode, 2)
        self.assertIn("slice empty", r.stderr)  # known to the vocabulary, but no entry carries it

    def test_a_section_the_phase_may_not_carry_stops(self):
        r = self.run_script("--packet", ".nucleos/workflow/packets/plan.md", "--memory-full", phase="execute")
        self.assertEqual(r.returncode, 2)
        self.assertIn("not allowed", r.stderr)

    def test_the_memory_index_names_the_state_dir_memory(self):
        r = self.run_script("--packet", ".nucleos/workflow/packets/plan.md", "--memory-index", phase="plan")
        self.assertEqual(r.returncode, 0, r.stderr)
        text = (self.state / "prompts" / "t1-plan-1.md").read_bytes().decode("utf-8")
        self.assertIn("INVENTORY", text)
        self.assertIn((self.state / "memory.md").as_posix(), text)

    def test_an_existing_archive_is_not_overwritten(self):
        args = ("--packet", ".nucleos/workflow/packets/execute.md", "--memory-tags", "workflow")
        self.assertEqual(self.run_script(*args).returncode, 0)
        r = self.run_script(*args)
        self.assertEqual(r.returncode, 2)
        self.assertIn("already exists", r.stderr)

    def test_no_project_json_stops_with_a_clear_message(self):
        (self.root / ".nucleos" / "workflow" / "project.json").unlink()
        r = self.run_script("--packet", ".nucleos/workflow/packets/execute.md", "--memory-tags", "workflow")
        self.assertEqual(r.returncode, 2)
        self.assertIn("project.json", r.stderr)

    def test_bootstrap_runs_before_project_yaml_exists(self):
        # Bootstrap is the phase that writes project.yaml, so a fresh project has none yet.
        shutil.copytree(BUNDLE / ".claude" / "skills" / "bootstrap", self.root / ".claude" / "skills" / "bootstrap")
        (self.state / "project.yaml").unlink()
        r = self.run_script(phase="bootstrap")
        self.assertEqual(r.returncode, 0, r.stderr)
        manifest = json.loads((self.state / "prompts" / "t1-bootstrap-1.manifest.json").read_text(encoding="utf-8"))
        self.assertNotIn("project_yaml", manifest["prompt_sections"])

    def test_orchestrate_node_phase_assembles_with_the_node_packet(self):
        shutil.copytree(BUNDLE / ".claude" / "skills" / "orchestrate-node",
                        self.root / ".claude" / "skills" / "orchestrate-node")
        r = self.run_script("--packet", ".nucleos/workflow/packets/node.md", "--memory-tags", "workflow",
                            phase="orchestrate_node")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertIn("wf-orchestrator", r.stdout)

    def test_a_missing_project_yaml_still_stops_a_phase_that_reads_it(self):
        (self.state / "project.yaml").unlink()
        r = self.run_script("--packet", ".nucleos/workflow/packets/execute.md", "--memory-tags", "workflow")
        self.assertEqual(r.returncode, 2)
        self.assertIn("project.yaml", r.stderr)

    def _synth_skill(self):
        # A stub: the real synthesizer skill is authored beside this script, not needed to test it.
        skill = self.root / ".claude" / "skills" / "synthesizer"
        skill.mkdir(parents=True)
        (skill / "SKILL.md").write_text("---\nname: synthesizer\n---\nFold the outputs.\n", encoding="utf-8")

    def _prior(self):
        prior = Path(self._tmp.name) / "prior.md"
        prior.write_text("node outputs\n", encoding="utf-8")
        return str(prior)

    def test_synthesize_carries_exactly_skill_objective_and_prior_artifacts(self):
        self._synth_skill()
        r = self.run_script("--prior-artifacts", self._prior(), phase="synthesize")
        self.assertEqual(r.returncode, 0, r.stderr)
        manifest = json.loads(
            (self.state / "prompts" / "t1-synthesize-1.manifest.json").read_text(encoding="utf-8"))
        self.assertEqual(manifest["prompt_sections"], ["phase_skill", "objective", "prior_artifacts"])
        self.assertIn("wf-synthesizer", r.stdout)

    def test_synthesize_rejects_a_packet(self):
        self._synth_skill()
        r = self.run_script("--packet", ".nucleos/workflow/packets/execute.md",
                            "--prior-artifacts", self._prior(), phase="synthesize")
        self.assertEqual(r.returncode, 2)
        self.assertIn("not allowed", r.stderr)

    def test_synthesize_requires_prior_artifacts(self):
        self._synth_skill()
        r = self.run_script(phase="synthesize")
        self.assertEqual(r.returncode, 2)
        self.assertIn("requires `prior_artifacts`", r.stderr)


class TreePhases(unittest.TestCase):
    """The tree_leaf / tree_orchestrate model-routing phases and their cockpits."""

    @classmethod
    def setUpClass(cls):
        import importlib.util
        spec = importlib.util.spec_from_file_location("assemble_prompt_mod", SCRIPT)
        cls.mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(cls.mod)
        cls.contract = (BUNDLE / ".nucleos" / "workflow" / "prompt-contract.yaml").read_text(encoding="utf-8")

    def _block(self, phase):
        lines = self.contract.splitlines()
        start = next((i for i, l in enumerate(lines) if l == f"  {phase}:"), None)
        self.assertIsNotNone(start, f"no `{phase}` block in prompt-contract.yaml")
        out = []
        for l in lines[start + 1:]:
            if l.startswith("    "):
                out.append(l.strip())
            elif l.strip() and not l.strip().startswith("#"):
                break
        return out

    def test_tree_leaf_maps_to_the_wf_leaf_cockpit(self):
        self.assertEqual(self.mod.PHASE_COCKPIT.get("tree_leaf"), "wf-leaf")

    def test_tree_orchestrate_maps_to_the_wf_tree_orchestrator_cockpit(self):
        self.assertEqual(self.mod.PHASE_COCKPIT.get("tree_orchestrate"), "wf-tree-orchestrator")

    def test_tree_phases_have_a_skill_mapping(self):
        self.assertIn("tree_leaf", self.mod.PHASE_SKILL)
        self.assertIn("tree_orchestrate", self.mod.PHASE_SKILL)

    def test_contract_has_a_block_for_tree_leaf(self):
        block = self._block("tree_leaf")
        self.assertTrue(any(l.startswith("allowed:") for l in block), block)
        self.assertTrue(any(l.startswith("required:") for l in block), block)

    def test_contract_has_a_block_for_tree_orchestrate_like_orchestrate_node(self):
        self.assertEqual(self._block("tree_orchestrate"), self._block("orchestrate_node"))


if __name__ == "__main__":
    unittest.main()
