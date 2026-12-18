export interface ChatMessage {
  sender: string
  trackNamespace: string[]
  text: string
  timestamp: number
  isLocal: boolean
}
