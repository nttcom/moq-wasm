/// The language of the example pages, Japanese or English, chosen with the top bar's switch and kept in
/// localStorage. Without a stored choice, a browser asking for Japanese gets Japanese and any other gets
/// English.
///
/// The head script of vite.config.mjs resolves the language before the first paint, sets
/// `<html lang>`, and swaps the static HTML to English: an element's `data-en` replaces its own text
/// (its child elements stay), and `data-en-<attribute>` replaces that attribute, such as
/// `data-en-placeholder` or `data-en-data-title`. Text built in script picks its language with `t`.

export type Lang = 'ja' | 'en'

/// Mirrored by the head script of vite.config.mjs.
const LANG_KEY = 'moqt.lang'

export const lang: Lang = document.documentElement.lang === 'en' ? 'en' : 'ja'

export function t(ja: string, en: string): string {
  return lang === 'en' ? en : ja
}

/// Stores the choice and reloads, so text already built in the old language is built again.
export function switchLang(next: Lang): void {
  localStorage.setItem(LANG_KEY, next)
  window.location.reload()
}
