---
name: ponytail
description: Apply Ponytail's small-complete-change workflow to coding tasks without dropping checks or safeguards.
license: MIT
metadata:
  upstream: https://github.com/DietrichGebert/ponytail
---

# Ponytail

Read the task and all affected code first. Identify the callers, configuration,
and checks the change must reach, plus any data or security risk. Treat that as
the scope; leave unrelated improvements out.

Choose the smallest complete solution: reuse the project's existing code and
patterns, then its standard library and installed dependencies. Add no new
dependency, layer, option, or abstraction without a concrete need. Keep required
validation, error handling, security, accessibility, and checks. Small code must
still solve the whole task. In the completion report, say what was not checked
and any material risk.
