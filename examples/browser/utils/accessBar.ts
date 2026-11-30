import { type Access, CAUTION, access } from './access'
import { icon, tip } from './icon'
import { temporaryStatus } from './temporaryStatus'
import { t } from './i18n'

/// The chip at the end of the app shell that shows which namespace root the page uses and who can see it.
export function createAccessBar(): HTMLElement {
  const bar = document.createElement('aside')
  bar.setAttribute('role', 'note')
  bar.setAttribute('aria-label', t('接続モード', 'Access mode'))
  bar.className = `access-bar ${access.kind}`
  bar.replaceChildren(...content(access))
  return bar
}

function content(access: Access): HTMLElement[] {
  switch (access.kind) {
    case 'public':
      return [
        dot(),
        label(t('公開', 'Public')),
        detail(t('誰でも視聴できます', 'Anyone can watch')),
        info(
          t(
            'anon に公開されます。機密・個人情報は入力不可（一覧で一時トークンに切替可）',
            'Published to anon. Do not enter confidential or personal information (switch to a temporary token on the example list)'
          ),
          'warning'
        )
      ]
    case 'given':
      return [
        dot(),
        label(t('トークン', 'Token')),
        detail(
          t(`URL トークン（${access.namespaceRoot}）で接続`, `Connected with the URL token (${access.namespaceRoot})`)
        )
      ]
    case 'unavailable':
      return [dot(), label(t('一時トークン', 'Temporary token')), detail(access.reason), info(access.reason, 'danger')]
    case 'temporary': {
      const [app, remaining, copy] = temporaryStatus(access, (minutes) =>
        t(`残り ${minutes} 分`, `${minutes} min left`)
      )
      app.classList.add('access-detail')
      return [
        dot(),
        label(t('一時トークン', 'Temporary token')),
        app,
        remaining,
        info(
          t(
            `共有リンクを知る人だけが参加・視聴できます。${CAUTION}`,
            `Only people with the shared link can join and watch. ${CAUTION}`
          )
        ),
        copy
      ]
    }
  }
}

function dot(): HTMLElement {
  const element = document.createElement('span')
  element.className = 'access-dot'
  element.setAttribute('aria-hidden', 'true')
  return element
}

function label(value: string): HTMLElement {
  const element = document.createElement('b')
  element.textContent = value
  return element
}

function detail(value: string): HTMLElement {
  const element = document.createElement('span')
  element.className = 'access-detail'
  element.textContent = value
  return element
}

/// The ⓘ of the chip, opening leftward from its end. A `warning` (the public app, open to everyone) or a
/// `danger` (no token) mark takes that color and icon in place of the ⓘ.
function info(note: string, tone?: 'warning' | 'danger'): HTMLElement {
  const element = tip(note)
  element.classList.add('end')
  if (tone) {
    element.classList.add(tone)
    element.replaceChildren(icon(tone === 'warning' ? 'triangle-alert' : 'circle-alert'))
  }
  return element
}
