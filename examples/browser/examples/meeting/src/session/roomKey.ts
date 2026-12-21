/// Example-only key distribution: every participant derives the same 16-byte
/// room key from the passphrase. Use a real key agreement in production.
export const ROOM_KEY_ID = 1n

export async function deriveRoomKey(passphrase: string): Promise<Uint8Array> {
  const digest = await crypto.subtle.digest('SHA-256', new TextEncoder().encode(passphrase))
  return new Uint8Array(digest).slice(0, 16)
}
