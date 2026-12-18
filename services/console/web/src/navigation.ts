import type { IconName } from './icons'

export type Page =
  | 'overview'
  | 'auth'
  | 'tokens'
  | 'streamKeys'
  | 'analytics'
  | 'observability'
  | 'recordings'
  | 'media'
  | 'apps'
  | 'members'
  | 'project'
  | 'billing'

export type SoonPage = Extract<Page, 'analytics' | 'media' | 'billing'>

type NavItem = { page: Page; label: string; icon: IconName; soon?: boolean }

export const appNav: NavItem[] = [
  { page: 'overview', label: '概要', icon: 'gauge' },
  { page: 'auth', label: '認証（secret）', icon: 'key' },
  { page: 'tokens', label: 'トークン発行', icon: 'ticket' },
  { page: 'streamKeys', label: 'ストリームキー', icon: 'cast' },
  { page: 'analytics', label: 'Analytics', icon: 'chart', soon: true },
  { page: 'observability', label: 'Observability', icon: 'activity' },
  { page: 'recordings', label: '録画', icon: 'video' },
  { page: 'media', label: 'メディア処理', icon: 'film', soon: true }
]

export const projectNav: NavItem[] = [
  { page: 'apps', label: 'すべての app', icon: 'grid' },
  { page: 'members', label: 'メンバー', icon: 'users' },
  { page: 'project', label: 'プロジェクト設定', icon: 'settings' }
]

export const accountNav: NavItem[] = [{ page: 'billing', label: 'Billing', icon: 'card', soon: true }]

export const pageTitles: Record<Page, string> = {
  overview: '概要',
  auth: '認証',
  tokens: 'トークン発行',
  streamKeys: 'ストリームキー',
  analytics: 'Analytics',
  observability: 'Observability',
  recordings: '録画',
  media: 'メディア処理',
  apps: 'すべての app',
  members: 'メンバー',
  project: 'プロジェクト設定',
  billing: 'Billing'
}

export function isAppPage(page: Page): boolean {
  return appNav.some((item) => item.page === page)
}
