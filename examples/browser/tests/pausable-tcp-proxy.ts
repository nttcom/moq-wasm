import { createSocket } from 'node:dgram'
import { once } from 'node:events'
import { type Socket, connect, createServer } from 'node:net'

/// A TCP proxy to the relay that can hold back what the page sends. Its UDP
/// port is taken and dropped, so a page connecting to it falls back from
/// WebTransport to WebSocket.
export async function startPausableTcpProxy(targetPort: number) {
  const clients: Socket[] = []
  const server = createServer((client) => {
    const upstream = connect(targetPort, '127.0.0.1')
    clients.push(client)
    client.pipe(upstream).pipe(client)
    client.on('error', () => upstream.destroy())
    upstream.on('error', () => client.destroy())
  })
  await once(server.listen(0, '127.0.0.1'), 'listening')
  const address = server.address()
  if (address === null || typeof address === 'string') {
    throw new Error('the proxy has no TCP port')
  }
  const udpSink = createSocket('udp4')
  await new Promise<void>((resolve, reject) => {
    udpSink.once('error', reject)
    udpSink.bind(address.port, '127.0.0.1', resolve)
  })
  return {
    port: address.port,
    /// Holds back what the page sends until `resume`.
    pause: () => clients.forEach((client) => client.pause()),
    resume: () => clients.forEach((client) => client.resume()),
    close: () => {
      clients.forEach((client) => client.destroy())
      server.close()
      udpSink.close()
    }
  }
}
