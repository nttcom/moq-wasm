import type { ReactNode } from 'react'
import { Lock, MoreHorizontal } from 'lucide-react'
import type { CatalogDecryptionError } from 'moq-wasm/media'
import { MediaStreamVideo, PictureFrame } from './MediaStreamElements'
import { t } from '../../../../utils/i18n'

interface ParticipantTileProps {
  name: string
  testId?: string
  /// A remote source's player element and whether it has shown a frame;
  /// `undefined` for the local member, whose capture `stream` is shown instead.
  picture?: { element?: HTMLElement; shown: boolean }
  stream?: MediaStream | null
  label?: string
  speaking: boolean
  /// The member's newest transcribed utterance, while it is fresh.
  caption?: string
  footer?: ReactNode
  /// When set, the tile shows a details button that calls it.
  onOpenDetails?: () => void
  menuTestId?: string
  /// Why the member's catalog cannot be decrypted; the tile shows a lock and
  /// this reason instead of media.
  decryptionError?: CatalogDecryptionError
}

export function ParticipantTile({
  name,
  testId,
  picture,
  stream,
  label,
  speaking,
  caption,
  footer,
  onOpenDetails,
  menuTestId,
  decryptionError
}: ParticipantTileProps) {
  const avatar = <Avatar name={name} />
  return (
    <div
      data-testid={testId}
      className={`group relative h-full w-full overflow-hidden rounded-lg bg-gradient-to-b from-neutral-800 to-neutral-900 shadow-sm transition ${
        speaking ? 'ring-3 ring-success' : 'ring-1 ring-line'
      }`}
    >
      {decryptionError ? (
        <div
          data-testid="tile-decryption-error"
          data-decryption-error={decryptionError}
          className="flex h-full w-full flex-col items-center justify-center gap-2 px-4 text-center text-sm text-zinc-200"
        >
          <Lock data-testid="tile-decryption-lock" className="h-8 w-8" aria-hidden="true" />
          <span>{catalogDecryptionMessage(decryptionError)}</span>
        </div>
      ) : picture !== undefined ? (
        <PictureFrame element={picture.element} shown={picture.shown} placeholder={avatar} />
      ) : stream ? (
        <MediaStreamVideo stream={stream} muted fill />
      ) : (
        <div className="flex h-full w-full items-center justify-center">{avatar}</div>
      )}
      {caption && (
        <div
          data-testid="tile-caption"
          className="pointer-events-none absolute bottom-9 left-1/2 max-w-[90%] -translate-x-1/2 rounded-md bg-black/70 px-3 py-1 text-center text-sm text-white"
        >
          {caption}
        </div>
      )}
      <div className="pointer-events-none absolute bottom-2 left-2 max-w-[70%] truncate rounded-md bg-black/60 px-2 py-0.5 text-xs font-medium text-white backdrop-blur-sm">
        {label ? `${name} · ${label}` : name}
      </div>
      {onOpenDetails && (
        <button
          type="button"
          aria-label={t(`${name} の詳細`, `Details of ${name}`)}
          title={t('詳細', 'Details')}
          data-testid={menuTestId}
          onClick={onOpenDetails}
          className="absolute right-2 top-2 rounded-full bg-black/60 p-1.5 text-white opacity-0 transition hover:bg-black/80 focus:opacity-100 group-hover:opacity-100"
        >
          <MoreHorizontal className="h-4 w-4" />
        </button>
      )}
      {footer && (
        <div className="pointer-events-none absolute bottom-2 right-2 max-w-[60%] truncate rounded bg-black/50 px-1.5 py-0.5 font-mono text-[10px] text-zinc-200 opacity-0 transition group-hover:opacity-100">
          {footer}
        </div>
      )}
    </div>
  )
}

function catalogDecryptionMessage(reason: CatalogDecryptionError): string {
  switch (reason) {
    case 'missing-key':
      return t(
        'E2EE ルームです。パスフレーズを入れて参加してください',
        'This is an E2EE room. Join with the passphrase.'
      )
    case 'wrong-key':
      return t('パスフレーズが違うため再生できません', 'Cannot play: the passphrase is wrong.')
    case 'not-encrypted':
      return t('この参加者は暗号化していません', 'This participant is not using encryption.')
    case 'malformed':
      return t('この参加者のデータが壊れているため再生できません', "Cannot play: this participant's data is malformed.")
    default: {
      const exhaustive: never = reason
      return exhaustive
    }
  }
}

function Avatar({ name }: { name: string }) {
  return (
    <div className="flex h-16 w-16 items-center justify-center rounded-full bg-gradient-to-br from-teal-500 to-teal-800 text-2xl font-semibold text-white shadow-md ring-4 ring-white/5">
      {name.slice(0, 1).toUpperCase()}
    </div>
  )
}
