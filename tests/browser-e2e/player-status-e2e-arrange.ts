import { type Locator, expect } from '@playwright/test'

export async function expectPlayerStatus(
  status: Locator,
  key: string,
  values: Record<string, string | RegExp> = {},
  options?: { timeout?: number }
): Promise<void> {
  await expect(status).toHaveAttribute('data-status', key, options)
  for (const [name, value] of Object.entries(values)) {
    await expect(status).toHaveAttribute(`data-${name}`, value, options)
  }
}
