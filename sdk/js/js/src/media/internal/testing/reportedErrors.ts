import { test } from '@playwright/test'

export function collectReportedErrors(): unknown[] {
  const reported: unknown[] = []
  let original: PropertyDescriptor | undefined
  test.beforeEach(() => {
    reported.length = 0
    original = Object.getOwnPropertyDescriptor(globalThis, 'reportError')
    globalThis.reportError = (error: unknown) => reported.push(error)
  })
  test.afterEach(() => {
    if (original) {
      Object.defineProperty(globalThis, 'reportError', original)
    } else {
      Reflect.deleteProperty(globalThis, 'reportError')
    }
  })
  return reported
}
