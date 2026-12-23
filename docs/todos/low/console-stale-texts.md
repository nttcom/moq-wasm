# [XS] Correct two texts in the console

Next: change the hint at `services/console/web/src/modals.tsx:35` to 「後から変更できます。」.

## Goal

- The dialog that creates an app no longer says that its name cannot be changed; the overview page can rename it (`services/console/web/src/pages.tsx:81`).
- A recording whose finished transcript is empty says 「文字起こしはありません。」 in its detail, as the search view does (`recordings.tsx:767`). Today the detail shows only the download buttons (`recordings.tsx:618`).
