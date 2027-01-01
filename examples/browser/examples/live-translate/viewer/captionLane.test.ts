import { expect, test } from '@playwright/test'
import { CaptionLane } from './captionLane'

function piece(text: string, final = false): string {
  return JSON.stringify({ text, final })
}

test('pieces build a line until a final one, and closing clears the line', () => {
  const captions: string[] = []
  const lane = new CaptionLane((text) => captions.push(text))

  lane.push(piece('こん'))
  lane.push(piece('にちは', true))
  lane.push(piece('次'))
  lane.close()
  lane.push(piece('閉じた後'))

  expect(captions).toEqual(['こん', 'こんにちは', '次', ''])
})

test('a line past its limit drops the oldest text in one step', () => {
  const captions: string[] = []
  const lane = new CaptionLane((text) => captions.push(text))

  lane.push(piece('a'.repeat(600)))
  lane.push(piece('b'))
  lane.close()

  expect(captions).toEqual(['a'.repeat(600), 'a'.repeat(299) + 'b', ''])
})
