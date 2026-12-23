import { useState } from 'react'
import './App.css'
import { JoinRoomForm } from './components/JoinRoomForm'
import { MeetingRoom } from './components/MeetingRoom'
import { useLocalSession } from './hooks/useLocalSession'
import type { LocalSessionOptions } from './session/localSession'

function App() {
  const [joinError, setJoinError] = useState<Error | null>(null)
  const { session, connect, disconnect, isInitializing } = useLocalSession()

  const handleJoin = async (options: LocalSessionOptions) => {
    try {
      await connect(options)
      setJoinError(null)
    } catch (error) {
      console.error('Failed to join room:', error)
      const err = error instanceof Error ? error : new Error('Failed to join room')
      setJoinError(err)
    }
  }

  const handleLeave = async () => {
    try {
      await disconnect()
    } catch (error) {
      console.error('Failed to leave room:', error)
    }
  }

  return (
    <>
      {!session ? (
        <JoinRoomForm onJoin={handleJoin} joinError={joinError} connecting={isInitializing} />
      ) : (
        <MeetingRoom session={session} onLeave={handleLeave} />
      )}
    </>
  )
}

export default App
