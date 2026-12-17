import { type ServiceUrls, resolveServiceUrl } from '../../../../utils/serviceUrl'

const RECORDER_URLS: ServiceUrls = {
  param: 'recorderUrl',
  /// `recorder serve` listens here by default.
  local: 'http://localhost:8096',
  cloud: 'https://recorder.moqt.research.skyway.io'
}

export function resolveRecorderUrl(search: string, relayUrl: string): string {
  return resolveServiceUrl(search, relayUrl, RECORDER_URLS)
}
