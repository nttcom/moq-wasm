import { Dispatch, SetStateAction, useEffect } from 'react'
import { LocalSession, LocalSessionState } from '../session/localSession'
import { Room } from '../types/room'
import { ChatMessage } from '../types/chat'
import { RemoteMember } from '../types/member'
import { addOrUpdateRemoteMember, removeRemoteMember } from '../utils/state/roomState'

interface EventHandlerParams {
  session: LocalSession
  setRoom: Dispatch<SetStateAction<Room>>
  setChatMessages: Dispatch<SetStateAction<ChatMessage[]>>
  /// Whether the transcriber bot's namespace is published in the room.
  setTranscriberPresent: Dispatch<SetStateAction<boolean>>
}

export function useSessionEventHandlers({
  session,
  setRoom,
  setChatMessages,
  setTranscriberPresent
}: EventHandlerParams) {
  useEffect(() => {
    session
      .watchRoom({
        onMemberAdd: (member, broadcast) => {
          session.players.add(member.userName, broadcast)
          setRoom((currentRoom) => addOrUpdateRemoteMember(currentRoom, member.userName, broadcast.namespace))
        },
        onMemberRemove: (member) => {
          session.players.remove(member.userName)
          setRoom((currentRoom) => {
            const removedMember = currentRoom.remoteMembers.get(member.userName)
            if (!removedMember) {
              return currentRoom
            }
            unsubscribeChat(session, removedMember)
            return removeRemoteMember(currentRoom, member.userName)
          })
        },
        onTranscriberChange: setTranscriberPresent
      })
      .catch((error) => console.error('Failed to watch the room:', error))
    return () => {
      session.setRoomWatchHandlers(null)
    }
  }, [session, setRoom, setTranscriberPresent])

  useEffect(() => {
    const handleChat = createChatHandler(session, setChatMessages)
    session.setOnChatMessageHandler(handleChat)
    return () => {
      session.setOnChatMessageHandler(null)
    }
  }, [session, setChatMessages])
}

function unsubscribeChat(session: LocalSession, member: RemoteMember) {
  if (member.chat.subscribeId === undefined) {
    return
  }
  void session.unsubscribe(member.chat.subscribeId).catch((error) => {
    console.warn(`[meeting] failed to unsubscribe the chat of member ${member.id}`, error)
  })
}

function createChatHandler(session: LocalSession, setChatMessages: Dispatch<SetStateAction<ChatMessage[]>>) {
  return (message: ChatMessage) => {
    if (session.status !== LocalSessionState.Ready) {
      return
    }
    setChatMessages((prev) => [...prev, message])
  }
}
