export type BotOptionValue = string | number | boolean

export type BotOptionTable = Record<string, BotOptionValue[]>

/// The option allow-list in the answer of `GET /bot-types/:type`. A missing `options` (an older
/// `bot-dispatcher`) is an empty table; a malformed table is `undefined`.
export function parseBotOptionTable(body: unknown): BotOptionTable | undefined {
  if (typeof body !== 'object' || body === null || Array.isArray(body)) {
    return undefined
  }
  if (!('options' in body)) {
    return {}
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
