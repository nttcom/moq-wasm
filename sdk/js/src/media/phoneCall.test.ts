import { expect, test } from '@playwright/test'
import { PhoneCall } from './phoneCall'
import { FakeTextTrackSession } from './player/testing/fakeTextTrackSession'
import { FakeCaptureEnvironment, FakeTrack } from './testing/fakeCaptureEnvironment'
import { settle } from '../testing/settle'

const CALL = ['app', 'room', 'phone', 'abc']
const LOCAL = ['app', 'room', 'page']

/// Publishes through the capture fakes and keeps what is written to `control`.
class CallSession extends FakeTextTrackSession {
  readonly commands: unknown[] = []
  onCommand: () => Promise<void> = async () => {}

  constructor(private readonly capture: FakeCaptureEnvironment) {
    super()
  }

  broadcast(namespace: string[]) {
    return this.capture.session.broadcast(namespace)
  }

  async publishTrack() {
    return {
      writeGroup: async (payload: Uint8Array) => {
        this.commands.push(JSON.parse(new TextDecoder().decode(payload)))
        await this.onCommand()
      },
      end: async () => {}
    }
  }
}

let environment: FakeCaptureEnvironment

test.beforeEach(() => {
  environment = FakeCaptureEnvironment.install()
})

test.afterEach(() => {
  environment.uninstall()
})

test('sendDtmf rejects without sending the digits left once the call ends', async () => {
  // Arrange
  const fake = new CallSession(environment)
  const audio = new FakeTrack('audio') as unknown as MediaStreamTrack
  const call = await PhoneCall.join(fake.session, { call: CALL, local: LOCAL, audio })
  await settle()
  const [states] = fake.open('call')
  fake.onCommand = async () => {
    states.deliver(0n, '{"state":"ended","reason":"486"}')
    await settle()
  }

  // Act
  const sent = call.sendDtmf('12')

  // Assert
  await expect(sent).rejects.toThrow('the call has ended')
  expect(fake.commands).toEqual([{ event: 'dtmf', digit: '1' }])
})
