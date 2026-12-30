import { test } from '@playwright/test'
import { replaceGlobals } from '../../../testing/replaceGlobals'

export function collectReportedErrors(): unknown[] {
  const reported: unknown[] = []
  let restoreGlobals = () => {}
  test.beforeEach(() => {
    reported.length = 0
    restoreGlobals = replaceGlobals({ reportError: (error: unknown) => reported.push(error) })
  })
  test.afterEach(() => {
    restoreGlobals()
  })
  return reported
}
