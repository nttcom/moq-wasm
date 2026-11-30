import { type Lang, lang, switchLang } from './i18n'

/// The EN / JP switch of the top bar.
export function createLangSwitch(): HTMLElement {
  const group = document.createElement('div')
  group.className = 'segmented lang-switch'
  group.setAttribute('role', 'group')
  group.setAttribute('aria-label', 'Language')
  for (const [value, label] of [
    ['en', 'EN'],
    ['ja', 'JP']
  ] as const satisfies [Lang, string][]) {
    const button = document.createElement('button')
    button.type = 'button'
    button.textContent = label
    button.setAttribute('aria-pressed', String(value === lang))
    button.addEventListener('click', () => {
      if (value !== lang) {
        switchLang(value)
      }
    })
    group.append(button)
  }
  return group
}
