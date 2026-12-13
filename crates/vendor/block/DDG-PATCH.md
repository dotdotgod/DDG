Source: crates.io `block` 0.1.6 (`0d8c1fef690941d3e7788d328517591fecc684c084084702d6ff1641e993699a`), by Steven Sheldon, MIT.

DDG takes the raw address of `_NSConcreteStackBlock` instead of declaring or referencing an uninhabited extern static (Rust #74840). Block layout and runtime calls are unchanged. The existing C calling convention is spelled explicitly to avoid `missing_abi` warnings.
