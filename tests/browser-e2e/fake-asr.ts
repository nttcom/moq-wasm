import { once } from 'node:events'
import { createServer } from 'node:http'
import { buffer } from 'node:stream/consumers'

export const FAKE_ASR_TEXT = 'これは偽の音声認識サービスの書き起こしです'

export async function startFakeHaasAsrServer(port: number) {
  const requests: { model: string; language: string; audioType: string }[] = []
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
