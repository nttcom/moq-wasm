import { ChevronLeft, ChevronRight, Radio, StepBack, StepForward } from 'lucide-react'
import { Button } from '../../../../lib/ui/button'
import { t } from '../../../../utils/i18n'
import { Kbd } from './Kbd'

interface Props {
  onSkipBack: () => void
  onSkipForward: () => void
  onStepBack: () => void
  onStepForward: () => void
  onReturnToLive: () => void
  canStepBack: boolean
  canStepForward: boolean
  canSkipForward: boolean
  disabled?: boolean
}

export function TransportControls({
  onSkipBack,
  onSkipForward,
  onStepBack,
  onStepForward,
  onReturnToLive,
  canStepBack,
  canStepForward,
  canSkipForward,
  disabled
}: Props) {
  return (
    <div className="flex flex-wrap items-center gap-2">
      <Button
        size="sm"
        variant="outline"
        title={t('1 秒戻す (←)', 'Back 1 s (←)')}
        onClick={onSkipBack}
        disabled={disabled || !canStepBack}
      >
        <StepBack className="h-4 w-4" />
        {t('1 秒', '1 s')}
        <Kbd>←</Kbd>
      </Button>
      <Button
        size="sm"
        variant="outline"
        title={t('1 コマ戻す (Shift+←)', 'Back 1 frame (Shift+←)')}
        onClick={onStepBack}
        disabled={disabled || !canStepBack}
      >
        <ChevronLeft className="h-4 w-4" />
        {t('1 コマ', '1 frame')}
        <Kbd>Shift</Kbd>
        <Kbd>←</Kbd>
      </Button>
      <Button
        size="sm"
        variant="outline"
        title={t('1 コマ進める (Shift+→)', 'Forward 1 frame (Shift+→)')}
        onClick={onStepForward}
        disabled={disabled || !canStepForward}
      >
        {t('1 コマ', '1 frame')}
        <ChevronRight className="h-4 w-4" />
        <Kbd>Shift</Kbd>
        <Kbd>→</Kbd>
      </Button>
      <Button
        size="sm"
        variant="outline"
        title={t('1 秒進める (→)', 'Forward 1 s (→)')}
        onClick={onSkipForward}
        disabled={disabled || !canSkipForward}
      >
        {t('1 秒', '1 s')}
        <StepForward className="h-4 w-4" />
        <Kbd>→</Kbd>
      </Button>
      <Button
        size="sm"
        variant="outline"
        onClick={onReturnToLive}
        disabled={disabled}
        title={t('LIVE に戻る', 'Back to LIVE')}
        className="ml-auto border-success/50 text-success hover:bg-success-soft"
      >
        <Radio className="h-4 w-4" />
        LIVE
        <Kbd>↑</Kbd>
      </Button>
    </div>
  )
}
