// Writes the licenses of the crates linked into the plugin library built for the host, to the
// path given as the argument. The release archives ship the file next to the library.
import { writeFileSync } from 'node:fs'

import { linkedCrates, renderEntries } from '../js/scripts/third-party-notices.mjs'

writeFileSync(
  process.argv[2],
  `# Third-party notices

The \`moqtsink\` plugin library links the following crates statically. A crate offered under several licenses is used under the MIT License, or under the Apache License 2.0 where it offers no MIT License.

${renderEntries(linkedCrates(['gst-plugin-moqt']))}
`
)
