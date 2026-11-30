import { type Access, shareUrl } from './access'
import { t } from './i18n'

type TemporaryAccess = Extract<Access, { kind: 'temporary' }>

/// The token's app, the link's remaining minutes (as `remainingText` words them) and a button that copies
/// the link, shown by the example list and by every example's access bar.
export function temporaryStatus(access: TemporaryAccess, remainingText: (minutes: number) => string): HTMLElement[] {
  const app = document.createElement('span')
  app.append(t('トークン ', 'Token '))
  const code = document.createElement('code')
  code.textContent = `${access.namespaceRoot.slice(0, 11)}…`
  code.title = access.namespaceRoot
  app.append(code)
  const remaining = document.createElement('span')
  const update = () => {
    const minutes = Math.max(Math.ceil((access.current().expiresAt * 1000 - Date.now()) / 60_000), 0)
    remaining.textContent = remainingText(minutes)
  }
  update()
  window.setInterval(update, 30_000)
  const copy = document.createElement('button')
  copy.type = 'button'
  copy.textContent = t('共有リンクをコピー', 'Copy shared link')
  copy.addEventListener('click', async () => {
    await navigator.clipboard.writeText(shareUrl(access.current()))
    copy.textContent = t('コピーしました', 'Copied')
    window.setTimeout(() => (copy.textContent = t('共有リンクをコピー', 'Copy shared link')), 2000)
  })
  return [app, remaining, copy]
}
