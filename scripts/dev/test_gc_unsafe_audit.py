"""Regression tests for source attribution in gc_unsafe_audit.py."""

import unittest

from gc_unsafe_audit import MULTIPLE, observations, report


def span(column):
    return dict(file_name="fixture.rs", line_start=17, line_end=17,
                column_start=column, column_end=column + 2, is_primary=True)


def diagnostic(code, message, column, children=()):
    return dict(code=dict(code=code), message=message, spans=[span(column)], children=children)


class AuditTests(unittest.TestCase):
    def test_shared_sites_and_same_line_operations_remain_distinct(self):
        block = diagnostic("unsafe_code", "usage of an `unsafe` block", 2)
        children = [
            dict(message="unsafe method call occurs here", spans=[span(11)]),
            dict(message="unsafe function call occurs here", spans=[span(23)]),
            dict(message="raw pointer dereference occurs here", spans=[span(31)]),
            dict(message="lint help", spans=[]),
        ]
        multi = diagnostic(MULTIPLE, "multiple operations", 2, children)
        production = set(observations("otter-vm", block))
        production.update(observations("otter-vm", multi))
        extra = diagnostic("unsafe_code", "implementation of an `unsafe` trait", 50)
        tests = production.union(observations("otter-vm", extra))
        result = report(production, tests)
        self.assertEqual(result["library"]["counts"]["otter-vm"], {
            "block": 1, "multi_block": 1, "unsafe_call": 2, "raw_deref": 1,
        })
        self.assertEqual(result["test_only"]["counts"]["otter-vm"], {"impl": 1})
        self.assertEqual(result["library"]["counts"]["otter-bytecode"], {})

    def test_unrelated_lints_do_not_mask_new_unsafe_classifications(self):
        unknown = diagnostic("unsafe_code", "future boundary", 4)
        cast = diagnostic("clippy::ptr_as_ptr", "pointer cast", 8)
        warning = diagnostic("unused", "unused variable", 12)
        entries = [site for d in (unknown, cast, warning) for site in observations("otter-gc", d)]
        self.assertEqual([site.kind for site in entries], ["other_unsafe", "pointer_conversion"])


if __name__ == "__main__":
    unittest.main()
