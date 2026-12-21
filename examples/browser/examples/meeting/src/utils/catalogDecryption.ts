import type { CatalogDecryptionError } from 'moq-wasm/media'

/// Messages a member tile shows when its catalog cannot be decrypted.
export const CATALOG_DECRYPTION_MESSAGES: Record<CatalogDecryptionError, { ja: string; en: string }> = {
  'missing-key': {
    ja: 'E2EE ルームです。パスフレーズを入れて参加してください',
    en: 'This is an E2EE room. Join with the passphrase.'
  },
  'wrong-key': {
    ja: 'パスフレーズが違うため再生できません',
    en: 'Cannot play: the passphrase is wrong.'
  },
  'not-encrypted': {
    ja: 'この参加者は暗号化していません',
    en: 'This participant is not using encryption.'
  }
}
