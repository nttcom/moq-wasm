# [S] Ship linked packages' NOTICE files in the third-party notices

Next: include `NOTICE*` files beside the license texts at `sdk/js/scripts/third-party-notices.mjs:113` (also used by `sdk/gstreamer`).

## Goal

A linked Apache-2.0 package's NOTICE is reproduced (Apache-2.0 §4(d)). The script reads only `LICENSE*` and `COPYING*`, and its check passes without them.
