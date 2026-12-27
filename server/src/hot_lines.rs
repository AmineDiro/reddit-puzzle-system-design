//! The cache lines of a `Session` that we need for one player, counted from its
//! start. Measured by recording every memory access; correct only for this
//! version of quiche and of the compiler. A wrong line costs time, nothing else.

use std::ops::Range;

pub const SEND: &[Range<usize>] = &[
    0..1,
    2..3,
    4..8,
    13..17,
    51..52,
    100..101,
    115..116,
    148..150,
    163..164,
    178..194,
    207..209,
    211..233,
    234..236,
];
