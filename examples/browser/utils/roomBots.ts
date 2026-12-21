/// The bots of a room, which the temporary-apps service starts, reports and stops on `bot-dispatcher` for the
/// page of a temporary app (docs/architecture/bot-dispatcher/architecture.md).

import { temporaryAppToken, temporaryAppsUrl } from './access'
import { type BotOptionTable, parseBotOptionTable } from './botOptionTable'
import { icon } from './icon'
import { getErrorMessage } from './page'
import { t } from './i18n'

export type { BotOptionTable, BotOptionValue } from './botOptionTable'

export type BotState = 'starting' | 'running' | 'stopping' | 'finished' | 'failed'

export interface RoomBot {
  id: string
  state: BotState
}

export interface BotChoice {
  id: string
  label: string
  options: object
}

export type BotOptionValue = string | number | boolean

export type BotOptionTable = Record<string, BotOptionValue[]>

/// A refused request: `status` is the HTTP status, such as 409 for a room that already runs a bot of
/// the type.
export class BotsError extends Error {
  constructor(
    message: string,
    readonly status: number
  ) {
    super(message)
  }
}

/// The room's latest bot of `type`, or `undefined` if it never had one or the temporary-apps service
/// has no `bot-dispatcher`.
export async function latestBot(type: string, namespacePrefix: string): Promise<RoomBot | undefined> {
  const query = new URLSearchParams({ namespace_prefix: namespacePrefix })
  const response = await send(`/bots/${type}?${query}`, {})
  return response.status === 404 ? undefined : answer<RoomBot>(response)
}

/// The option sets `bot-dispatcher` offers for `type`; empty if it configures none.
export async function botChoices(type: string): Promise<BotChoice[]> {
  const body = await answer<unknown>(await send(`/bot-types/${type}`, {}))
  const choices = parseBotChoices(body)
  if (choices === undefined) {
    throw new Error(`bot-dispatcher answered invalid choices for ${type}`)
  }
  return choices
}

/// The option allow-list `bot-dispatcher` publishes for `type`; empty if it has no table.
export async function botOptionTable(type: string): Promise<BotOptionTable> {
  const body = await answer<unknown>(await send(`/bot-types/${type}`, {}))
  const options = parseBotOptionTable(body)
  if (options === undefined) {
    throw new Error(`bot-dispatcher answered an invalid option table for ${type}`)
  }
  return options
}

function parseBotChoices(body: unknown): BotChoice[] | undefined {
  if (typeof body !== 'object' || body === null || !('choices' in body)) {
    return undefined
  }
  const { choices } = body as { choices: unknown }
  if (!Array.isArray(choices)) {
    return undefined
  }
  const parsed: BotChoice[] = []
  for (const choice of choices) {
    if (typeof choice !== 'object' || choice === null) {
      return undefined
    }
    const { id, label, options } = choice as Record<string, unknown>
    if (
      typeof id !== 'string' ||
      id.length === 0 ||
      typeof label !== 'string' ||
      label.length === 0 ||
      typeof options !== 'object' ||
      options === null ||
      Array.isArray(options)
    ) {
      return undefined
    }
    parsed.push({ id, label, options })
  }
  return parsed
}

function parseBotOptionTable(body: unknown): BotOptionTable | undefined {
  if (typeof body !== 'object' || body === null || !('options' in body)) {
    return undefined
  }
  const { options } = body as { options: unknown }
  if (typeof options !== 'object' || options === null || Array.isArray(options)) {
    return undefined
  }
  const entries: [string, BotOptionValue[]][] = []
  for (const [key, values] of Object.entries(options)) {
    if (!Array.isArray(values) || values.length === 0) {
      return undefined
    }
    const parsed: BotOptionValue[] = []
    for (const value of values) {
      if (typeof value !== 'string' && typeof value !== 'number' && typeof value !== 'boolean') {
        return undefined
      }
      parsed.push(value)
    }
    entries.push([key, parsed])
  }
  return Object.fromEntries(entries)
}

export async function startBot(type: string, namespacePrefix: string, options: object): Promise<RoomBot> {
  return answer(
    await send(`/bots/${type}`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ namespace_prefix: namespacePrefix, options })
    })
  )
}

/// The bot stops at its next heartbeat.
export async function stopBot(type: string, id: string): Promise<void> {
  const response = await send(`/bots/${type}/${encodeURIComponent(id)}`, { method: 'DELETE' })
  if (!response.ok) {
    await answer(response)
  }
}

async function send(path: string, init: RequestInit): Promise<Response> {
  const token = temporaryAppToken()
  if (!token) {
    throw new Error('bots need a temporary app')
  }
  const headers = new Headers(init.headers)
  headers.set('Authorization', `Bearer ${token}`)
  return fetch(`${temporaryAppsUrl()}${path}`, { ...init, headers })
}

async function answer<T>(response: Response): Promise<T> {
  const body = await response.json().catch(() => ({}))
  if (!response.ok) {
    throw new BotsError(body.error ?? `bot-dispatcher answered ${response.status}`, response.status)
  }
  return body as T
}

export type BotPresence = 'absent' | 'starting' | 'present'

export interface RoomBotButtonHooks {
  /// The options POSTed when starting the bot; omitted keys use the bot's defaults.
  options?: () => object
  /// Called when the bot's presence changes, with the options the latest start sent.
  onChange?: (presence: BotPresence, startedWith: object | undefined) => void
}

const BOT_BUTTON_LABELS: Record<BotPresence, string> = {
  absent: t('bot を参加させる', 'Add bot'),
  starting: t('bot 起動中…', 'Starting bot…'),
  present: t('bot 参加中', 'Bot joined')
}

/// The button that starts the room's bot of `type` for the page of a temporary app. It can be pressed
/// while the page is in the room and the bot is not, says the bot is starting until its broadcast
/// appears, and shows in `notice` why no bot could be started.
export class RoomBotButton {
  private inRoom = false
  private presence: BotPresence = 'absent'
  private startedWith: object | undefined

  constructor(
    private readonly type: string,
    private readonly room: string[],
    private readonly button: HTMLButtonElement,
    private readonly notice: HTMLElement,
    private readonly hooks: RoomBotButtonHooks = {}
  ) {
    notice.style.display = 'none'
    button.addEventListener('click', () => void this.start())
    this.render()
  }

  /// Call when the page joins or leaves the room. Leaving also forgets the bot and hides the notice.
  setInRoom(inRoom: boolean): void {
    this.inRoom = inRoom
    if (!inRoom) {
      this.presence = 'absent'
      this.startedWith = undefined
      this.notice.style.display = 'none'
    }
    this.render()
  }

  /// Call when the bot's broadcast is announced in the room or withdrawn.
  setBotPresent(present: boolean): void {
    this.presence = present ? 'present' : 'absent'
    this.render()
  }

  private async start(): Promise<void> {
    const options = this.hooks.options?.() ?? {}
    this.startedWith = options
    this.presence = 'starting'
    this.notice.style.display = 'none'
    this.render()
    try {
      await startBot(this.type, this.room.join('/'), options)
    } catch (error) {
      // On a 409 the room's bot was started by someone else, with settings this page does not know.
      this.startedWith = undefined
      if (!this.inRoom) {
        return
      }
      if (this.presence === 'starting') {
        this.presence = 'absent'
      }
      // 409: the room already runs one. It either appears in the room or is leaving it, and once it
      // has left the button starts another.
      if (!(error instanceof BotsError && error.status === 409)) {
        this.notice.textContent =
          error instanceof BotsError && error.status === 503
            ? t('空いているボットがありません', 'No bot is available')
            : t(`ボットを起動できません: ${getErrorMessage(error)}`, `Could not start a bot: ${getErrorMessage(error)}`)
        this.notice.style.display = ''
      }
      this.render()
    }
  }

  private render(): void {
    this.button.disabled = !this.inRoom || this.presence !== 'absent'
    this.button.replaceChildren(icon('plus'), BOT_BUTTON_LABELS[this.presence])
    this.hooks.onChange?.(this.presence, this.startedWith)
  }
}
