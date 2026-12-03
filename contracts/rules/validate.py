"""Reference validation for a rule plan before it can be activated.

The Rust executor must perform the same checks against its live inventory and
authenticated actor; this module does not grant authorization or run a plan.
"""

import json
from pathlib import Path

from jsonschema import Draft202012Validator, FormatChecker


SCHEMA = json.loads((Path(__file__).parent / "v1/plan.schema.json").read_text())
Draft202012Validator.check_schema(SCHEMA)
VALIDATOR = Draft202012Validator(SCHEMA, format_checker=FormatChecker())


def validate_plan(plan, household_id, capabilities):
    """Reject malformed plans, foreign or missing capabilities, and bad step graphs.

    capabilities maps (device_id, capability_id) to a record with household_id,
    value_type, readable and writable. It must come from the trusted inventory.
    """
    VALIDATOR.validate(plan)
    if plan["household_id"] != household_id:
        raise ValueError("plan belongs to another household")

    def check_capability(reference, needs_write):
        key = (reference["device_id"], reference["capability_id"])
        capability = capabilities.get(key)
        if not capability or capability["household_id"] != household_id:
            raise ValueError("unknown or foreign capability")
        if not capability["writable" if needs_write else "readable"]:
            raise ValueError("capability does not support this operation")
        value = reference["value"]
        valid_type = {
            "boolean": type(value) is bool,
            "number": type(value) in (int, float),
            "string": type(value) is str,
        }.get(capability["value_type"], False)
        if not valid_type:
            raise ValueError("value type does not match capability")

    if plan["trigger"]["type"] == "device_state":
        check_capability(plan["trigger"], False)
    for condition in plan["conditions"]:
        check_capability(condition, False)

    step_ids = [step["step_id"] for step in plan["steps"]]
    if len(step_ids) != len(set(step_ids)):
        raise ValueError("duplicate step id")
    dependencies = {}
    for step in plan["steps"]:
        check_capability(step, True)
        dependencies[step["step_id"]] = step["depends_on"]
    if any(dep not in dependencies for deps in dependencies.values() for dep in deps):
        raise ValueError("unknown dependency")

    visited = set()
    active = set()

    def visit(step_id):
        if step_id in active:
            raise ValueError("cyclic dependency")
        if step_id in visited:
            return
        active.add(step_id)
        for dependency in dependencies[step_id]:
            visit(dependency)
        active.remove(step_id)
        visited.add(step_id)

    for step_id in step_ids:
        visit(step_id)
