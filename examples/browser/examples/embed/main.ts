import 'moq-wasm/element'
import 'moq-wasm/media/player.css'
import 'moq-wasm/media/controls.css'
import { connectOptions } from '../../utils/access'
import { element, getErrorMessage, initializeMediaExamplePage, setStatus } from '../../utils/page'
import { startPageTelemetry } from '../../utils/pageTelemetry'
import { t } from '../../utils/i18n'

const url = element<HTMLInputElement>('url')
const namespace = element<HTMLInputElement>('namespace')
const player = element<HTMLElementTagNameMap['moq-player']>('player')

startPageTelemetry('embed', () => url.value.trim())
initializeMediaExamplePage('namespace')
player.token = connectOptions().token
showSnippet()

element<HTMLButtonElement>('playBtn').addEventListener('click', () => {
  player.setAttribute('src', url.value.trim())
  player.setAttribute('namespace', namespace.value.trim())
  setStatus('status', t(`再生中: ${namespace.value.trim()}`, `Playing: ${namespace.value.trim()}`), 'ok')
  showSnippet()
})
element<HTMLButtonElement>('stopBtn').addEventListener('click', () => {
  player.removeAttribute('src')
  setStatus('status', t('未接続', 'Not connected'), 'idle')
})
player.addEventListener('error', (event) => {
  setStatus(
    'status',
    t(
      `失敗: ${getErrorMessage((event as ErrorEvent).error)}`,
      `Failed: ${getErrorMessage((event as ErrorEvent).error)}`
    ),
    'error'
  )
})

function showSnippet(): void {
  element('snippet').textContent = [
    `<script type="module">import 'moq-wasm/element'</script>`,
    `<moq-player src="${url.value.trim()}" namespace="${namespace.value.trim()}" controls></moq-player>`
  ].join('\n')
}
