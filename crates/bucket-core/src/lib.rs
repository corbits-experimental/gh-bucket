//! Pure Sans-I/O core for `git-bucket` and `gh-bucket`: validated domain types,
//! DAG ordering, compressed `gb1_` tokens, generic merge-tree folding, surgical
//! conflict attribution, binary-search bisection with interacting-pair detection,
//! and pin files.

pub mod dag;
pub mod fold;
pub mod pins;
pub mod token;
pub mod types;
