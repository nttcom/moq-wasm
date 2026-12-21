/// Example-only key distribution; use a real key agreement in production.
export const ROOM_KEY_ID = 1n

export async function deriveRoomKey(passphrase: string): Promise<Uint8Array> {
  const digest = await crypto.subtle.digest('SHA-256', new TextEncoder().encode(passphrase))
  return new Uint8Array(digest).slice(0, 16)
}
