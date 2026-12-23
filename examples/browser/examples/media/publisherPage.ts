import { getErrorMessage, setStatusText } from '../../utils/page'
import { t } from '../../utils/i18n'

export function initializeStatuses(): void {
  setStatusText('publisher-connection-status', t('未接続', 'Not connected'))
  setStatusText('publisher-capture-status', t('キャプチャ前', 'Capture idle'))
  setStatusText('publisher-send-status', t('Publish していません', 'Not publishing'))
}

export function onClick(id: string, action: () => Promise<void>, statusId: string): void {
  document.getElementById(id)?.addEventListener('click', () => {
    action().catch((error: unknown) => {
      console.error(error)
      setStatusText(statusId, t(`失敗しました: ${getErrorMessage(error)}`, `Failed: ${getErrorMessage(error)}`))
    })
  })
}
