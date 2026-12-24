# [S] Let a page choose the language of the player controls

Next: decide the option below, then replace the literal strings in `sdk/js/src/media/controls/controlsMarkup.ts:4` and `playerControls.ts` (`renderFullscreen`).

## Goal

`PlayerControls` and `<moq-player>` show every `title` in one language with its `aria-label`: today titles are fixed Japanese and labels fixed English, and a page cannot change either.

## Plan

Needs a decision (new public option). Proposal: `new PlayerControls(container, player, onLog, { language: 'en' | 'ja' })` and a `language` attribute on `<moq-player>`, default `'en'` for both `title` and `aria-label`.
Open: the default (`'en'` changes today's tooltips), and whether to follow the page's `lang` without any option instead.
