import { createHash } from 'node:crypto'
import { once } from 'node:events'
import { createServer } from 'node:http'
import type { Duplex } from 'node:stream'
import { buffer } from 'node:stream/consumers'

export const FAKE_ASR_TEXT = 'これは偽の音声認識サービスの書き起こしです'

/// What the transcriber asked the fake for: a whole utterance on the transcription API, or a stream.
export type FakeAsrRequest = { model: string; language: string; audioType: string } | { stream: string | null }

export async function startFakeHaasAsrServer(port: number) {
  const requests: FakeAsrRequest[] = []
  let healthyAt = 0
  const server = createServer(async (request, response) => {
    if (request.method === 'GET' && request.url === '/health') {
      response.statusCode = Date.now() < healthyAt ? 503 : 200
      response.end()
      return
    }
    if (request.method === 'POST' && request.url === '/v1/audio/transcriptions') {
      const form = await new Response(await buffer(request), {
        headers: { 'content-type': request.headers['content-type'] ?? '' }
      }).formData()
      const audio = form.get('file')
      requests.push({
        model: String(form.get('model')),
        language: String(form.get('language')),
        audioType: audio instanceof Blob ? audio.type : ''
      })
      response.setHeader('content-type', 'application/json')
      response.end(JSON.stringify({ text: FAKE_ASR_TEXT }))
      return
    }
    response.statusCode = 404
    response.end()
  })
  server.on('upgrade', (request, socket) => {
    const url = new URL(request.url ?? '/', 'http://fake')
    if (url.pathname !== '/v1/stream') {
      socket.destroy()
      return
    }
    requests.push({ stream: url.searchParams.get('mode') })
    serveStream(socket, String(request.headers['sec-websocket-key']))
  })
  await once(server.listen(port, '127.0.0.1'), 'listening')
  return {
    requests,
    /// Makes `/health` return 503 for the next `milliseconds`, like a GPU service scaled to zero.
    unhealthyFor(milliseconds: number) {
      healthyAt = Date.now() + milliseconds
    },
    close: () => server.close()
  }
}

/// Answers like haas-asr-server's `/v1/stream`: the first half of `FAKE_ASR_TEXT` once audio arrives, then the
/// whole text after `{"type": "end"}`. The client's frames are small and unfragmented (RFC 6455 §5.2).
function serveStream(socket: Duplex, key: string) {
  const accept = createHash('sha1').update(`${key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11`).digest('base64')
  socket.write(
    `HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: ${accept}\r\n\r\n`
  )
  const sendJson = (value: unknown) => {
    const payload = Buffer.from(JSON.stringify(value))
    const header =
      payload.length < 126
        ? Buffer.from([0x81, payload.length])
        : Buffer.from([0x81, 126, payload.length >> 8, payload.length & 0xff])
    socket.write(Buffer.concat([header, payload]))
  }
  let pending = Buffer.alloc(0)
  let heard = false
  socket.on('data', (data: Buffer) => {
    pending = Buffer.concat([pending, data])
    for (;;) {
      const frame = readFrame(pending)
      if (frame === undefined) {
        return
      }
      pending = pending.subarray(frame.size)
      if (frame.opcode === 0x2 && !heard) {
        heard = true
        sendJson({ type: 'text', text: FAKE_ASR_TEXT.slice(0, FAKE_ASR_TEXT.length / 2) })
      } else if (frame.opcode === 0x1) {
        sendJson({ type: 'done', text: FAKE_ASR_TEXT })
        socket.end(Buffer.from([0x88, 0]))
      } else if (frame.opcode === 0x8) {
        socket.end()
      }
    }
  })
  socket.on('error', () => socket.destroy())
}

function readFrame(data: Buffer): { opcode: number; size: number } | undefined {
  if (data.length < 2) {
    return undefined
  }
  const opcode = data[0] & 0x0f
  const length = data[1] & 0x7f
  const lengthBytes = length === 126 ? 2 : length === 127 ? 8 : 0
  const payloadLength =
    length === 126 ? data.readUInt16BE(2) : length === 127 ? Number(data.readBigUInt64BE(2)) : length
  // Client frames carry a 4-byte mask.
  const size = 2 + lengthBytes + 4 + payloadLength
  return data.length < size ? undefined : { opcode, size }
}
