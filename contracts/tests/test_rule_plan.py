import json
import unittest
from pathlib import Path

from jsonschema import ValidationError

from contracts.rules.validate import VALIDATOR, validate_plan


EXAMPLES = Path(__file__).resolve().parents[1] / "rules/v1/examples"
CAPABILITIES = {
    ("device:living-light", "power"): {
        "household_id": "home:demo", "value_type": "boolean",
        "readable": True, "writable": True,
    },
    ("device:living-tv", "power"): {
        "household_id": "home:demo", "value_type": "boolean",
        "readable": True, "writable": True,
    },
}


class RulePlanTests(unittest.TestCase):
    def example(self, name):
        return json.loads((EXAMPLES / name).read_text(encoding="utf-8"))

    def test_examples_are_valid_and_use_known_capabilities(self):
        for path in EXAMPLES.glob("*.json"):
            with self.subTest(path=path.name):
                validate_plan(self.example(path.name), "home:demo", CAPABILITIES)

    def test_unknown_capability_and_foreign_household_are_rejected(self):
        plan = self.example("light-manual.json")
        plan["steps"][0]["capability_id"] = "unlock"
        with self.assertRaisesRegex(ValueError, "unknown or foreign capability"):
            validate_plan(plan, "home:demo", CAPABILITIES)
        plan = self.example("light-manual.json")
        with self.assertRaisesRegex(ValueError, "another household"):
            validate_plan(plan, "home:other", CAPABILITIES)

    def test_invalid_operation_and_missing_policy_are_rejected(self):
        plan = self.example("light-manual.json")
        plan["steps"][0]["operation"] = "toggle"
        with self.assertRaises(ValidationError):
            validate_plan(plan, "home:demo", CAPABILITIES)
        plan = self.example("light-manual.json")
        del plan["steps"][0]["on_failure"]
        self.assertFalse(VALIDATOR.is_valid(plan))
        plan = self.example("light-manual.json")
        plan["trigger"] = {"type": "at", "at": "tomorrow"}
        self.assertFalse(VALIDATOR.is_valid(plan))

    def test_dependency_graph_cannot_be_missing_or_cyclic(self):
        plan = self.example("movie-scene.json")
        plan["steps"][1]["depends_on"] = ["step:absent"]
        with self.assertRaisesRegex(ValueError, "unknown dependency"):
            validate_plan(plan, "home:demo", CAPABILITIES)
        plan = self.example("movie-scene.json")
        plan["steps"][0]["depends_on"] = ["step:tv"]
        with self.assertRaisesRegex(ValueError, "cyclic dependency"):
            validate_plan(plan, "home:demo", CAPABILITIES)

    def test_value_type_and_duplicate_steps_are_rejected(self):
        plan = self.example("light-manual.json")
        plan["steps"][0]["value"] = "yes"
        with self.assertRaisesRegex(ValueError, "value type"):
            validate_plan(plan, "home:demo", CAPABILITIES)
        plan = self.example("movie-scene.json")
        plan["steps"][1]["step_id"] = "step:lights"
        with self.assertRaisesRegex(ValueError, "duplicate step"):
            validate_plan(plan, "home:demo", CAPABILITIES)


if __name__ == "__main__":
    unittest.main()
