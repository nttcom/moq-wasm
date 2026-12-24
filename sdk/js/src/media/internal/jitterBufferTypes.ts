import type { ReceivedObject } from '../../core/session'
import type { LocHeader } from './loc'

export type SubgroupObjectWithLoc = Pick<
  ReceivedObject,
  'subgroupId' | 'objectId' | 'objectPayloadLength' | 'objectPayload' | 'objectStatus'
> & {
  locHeader?: LocHeader
}

export type SubgroupWorkerMessage = {
  type: 'object'
  groupId: bigint
  subgroupStreamObject: SubgroupObjectWithLoc
  codec?: string
}

export type AudioCatalogMessage = {
  type: 'catalog'
  codec?: string
  sampleRate?: number
  channels?: number
  descriptionBase64?: string
  datagram?: boolean
  dred?: boolean
}
