import { useEffect, useRef, useState } from 'react'

import type { ConsoleApp, ConsoleProject } from './api'
import { Icon, type IconName } from './icons'
import { accountNav, appNav, projectNav, type Page } from './navigation'

type Props = {
  projects: ConsoleProject[]
  project: ConsoleProject | null
  apps: ConsoleApp[]
  current: ConsoleApp | null
  page: Page
  email: string
  onSelectProject: (projectId: string) => void
  onCreateProject: () => void
  onSelectApp: (appId: string) => void
  onNavigate: (page: Page) => void
  onCreateApp: () => void
}

export function Sidebar({
  projects,
  project,
  apps,
  current,
  page,
  email,
  onSelectProject,
  onCreateProject,
  onSelectApp,
  onNavigate,
  onCreateApp
}: Props) {
  return (
    <aside className="flex h-screen flex-col bg-navy text-white">
      <div className="flex h-16 shrink-0 items-center gap-2.5 border-b border-white/12 px-5">
        <span className="grid size-7 place-items-center rounded-[7px] bg-primary text-xs font-bold">MQ</span>
        <span className="text-[15px] font-bold">MoQ Console</span>
      </div>
      <Switcher
        label="プロジェクトを切り替え"
        icon="users"
        heading="プロジェクトを切り替え"
        title={project?.name ?? 'プロジェクトがありません'}
        subtitle={project && roleLabels[project.role]}
        items={projects.map((each) => ({
          key: each.projectId,
          title: each.name,
          subtitle: roleLabels[each.role],
          selected: each.projectId === project?.projectId,
          onSelect: () => onSelectProject(each.projectId)
        }))}
        actions={[{ label: 'プロジェクトを作成', primary: true, onClick: onCreateProject }]}
      />
      {project && (
        <Switcher
          label="app を切り替え"
          icon="box"
          heading="APP を切り替え"
          title={current ? displayName(current) : 'app がありません'}
          subtitle={current?.appId ?? null}
          monospaceSubtitle
          items={apps.map((app) => ({
            key: app.appId,
            title: displayName(app),
            subtitle: app.appId,
            selected: app.appId === current?.appId,
            onSelect: () => onSelectApp(app.appId)
          }))}
          actions={[
            { label: 'すべての app', onClick: () => onNavigate('apps') },
            { label: 'app を作成', primary: true, onClick: onCreateApp }
          ]}
        />
      )}
      <nav aria-label="メニュー" className="flex flex-1 flex-col gap-0.5 overflow-y-auto px-2.5 py-2">
        {(current?.demo ? appNav.filter((item) => item.page === 'observability') : appNav).map((item) => (
          <NavButton key={item.page} {...item} active={page === item.page} onClick={() => onNavigate(item.page)} />
        ))}
        <NavHeading>プロジェクト</NavHeading>
        {projectNav.map((item) => (
          <NavButton key={item.page} {...item} active={page === item.page} onClick={() => onNavigate(item.page)} />
        ))}
        <NavHeading>アカウント</NavHeading>
        {accountNav.map((item) => (
          <NavButton key={item.page} {...item} active={page === item.page} onClick={() => onNavigate(item.page)} />
        ))}
      </nav>
      <UserRow email={email} />
    </aside>
  )
}

export const roleLabels: Record<ConsoleProject['role'], string> = { owner: 'オーナー', member: 'メンバー' }

function NavHeading({ children }: { children: string }) {
  return <p className="px-3 pt-3.5 pb-1.5 text-[10px] font-bold tracking-widest text-white/45">{children}</p>
}

type NavButtonProps = {
  label: string
  icon: IconName
  soon?: boolean
  active: boolean
  onClick: () => void
}

function NavButton({ label, icon, soon, active, onClick }: NavButtonProps) {
  return (
    <button
      type="button"
      onClick={onClick}
      aria-current={active ? 'page' : undefined}
      className={`flex items-center gap-2.75 rounded-lg px-3 py-2.25 text-left text-[13.5px] font-medium transition-colors focus-visible:outline-2 focus-visible:outline-white ${
        active ? 'bg-primary text-white' : 'text-white/80 hover:bg-white/8'
      } ${soon && !active ? 'opacity-60' : ''}`}
    >
      <Icon name={icon} size={17} />
      <span className="flex-1">{label}</span>
      {soon && <span className="rounded-full bg-white/14 px-2 py-0.5 text-[10px] font-bold">準備中</span>}
    </button>
  )
}

type SwitcherItem = { key: string; title: string; subtitle: string; selected: boolean; onSelect: () => void }

type SwitcherAction = { label: string; primary?: boolean; onClick: () => void }

type SwitcherProps = {
  label: string
  icon: IconName
  heading: string
  title: string
  subtitle: string | null
  monospaceSubtitle?: boolean
  items: SwitcherItem[]
  actions: SwitcherAction[]
}

function Switcher({ label, icon, heading, title, subtitle, monospaceSubtitle, items, actions }: SwitcherProps) {
  const [open, setOpen] = useState(false)
  const root = useRef<HTMLDivElement>(null)
  useEffect(() => {
    if (!open) {
      return
    }
    const closeOutside = (event: MouseEvent) => {
      if (!root.current?.contains(event.target as Node)) {
        setOpen(false)
      }
    }
    const closeOnEscape = (event: KeyboardEvent) => {
      if (event.key === 'Escape') {
        setOpen(false)
      }
    }
    document.addEventListener('mousedown', closeOutside)
    document.addEventListener('keydown', closeOnEscape)
    return () => {
      document.removeEventListener('mousedown', closeOutside)
      document.removeEventListener('keydown', closeOnEscape)
    }
  }, [open])
  const choose = (action: () => void) => {
    setOpen(false)
    action()
  }
  const subtitleFont = monospaceSubtitle ? 'font-mono' : ''
  return (
    <div ref={root} className="relative mx-3.5 mt-4 mb-1.5">
      <button
        type="button"
        aria-label={label}
        aria-haspopup="menu"
        aria-expanded={open}
        onClick={() => setOpen(!open)}
        className={`flex w-full items-center gap-2.5 rounded-lg border border-white/18 px-3 py-2.5 text-left focus-visible:outline-2 focus-visible:outline-white ${
          open ? 'bg-white/16' : 'bg-white/8 hover:bg-white/12'
        }`}
      >
        <span className="grid size-7 shrink-0 place-items-center rounded-md bg-white/10">
          <Icon name={icon} size={16} />
        </span>
        <span className="min-w-0 flex-1">
          <span className="block truncate text-[13px] font-bold">{title}</span>
          {subtitle && <span className={`block truncate text-[11px] text-white/60 ${subtitleFont}`}>{subtitle}</span>}
        </span>
        <Icon name="switch" size={16} className="shrink-0 text-white/70" />
      </button>
      {open && (
        <div
          role="menu"
          className="absolute inset-x-0 top-full z-20 mt-1.5 animate-pop rounded-[10px] border border-line bg-white py-2 text-body shadow-pop"
        >
          <p className="px-3.5 pt-1 pb-2 text-[10px] font-bold tracking-widest text-subtle">{heading}</p>
          {items.map((item) => (
            <button
              key={item.key}
              type="button"
              role="menuitem"
              onClick={() => choose(item.onSelect)}
              className="flex w-full items-start gap-2.5 px-3.5 py-2 text-left hover:bg-brand-50"
            >
              <span
                className={`mt-1.5 size-1.5 shrink-0 rounded-full ${item.selected ? 'bg-primary' : 'bg-line-strong'}`}
              />
              <span className="min-w-0">
                <span className="block truncate text-[13px] font-bold text-strong">{item.title}</span>
                <span className={`block truncate text-[11px] text-subtle ${subtitleFont}`}>{item.subtitle}</span>
              </span>
            </button>
          ))}
          <div className="my-1.5 border-t border-divider" />
          {actions.map((action) =>
            action.primary ? (
              <button
                key={action.label}
                type="button"
                role="menuitem"
                onClick={() => choose(action.onClick)}
                className="flex w-full items-center gap-1.5 px-3.5 py-2 text-left text-[13px] font-bold text-primary hover:bg-brand-50"
              >
                <Icon name="plus" size={14} />
                {action.label}
              </button>
            ) : (
              <button
                key={action.label}
                type="button"
                role="menuitem"
                onClick={() => choose(action.onClick)}
                className="block w-full px-3.5 py-2 text-left text-[13px] hover:bg-brand-50"
              >
                {action.label}
              </button>
            )
          )}
        </div>
      )}
    </div>
  )
}

function UserRow({ email }: { email: string }) {
  return (
    <div className="flex shrink-0 items-center gap-3 border-t border-white/12 px-4 py-3.5">
      <span className="grid size-8 shrink-0 place-items-center rounded-full bg-primary text-xs font-bold uppercase">
        {email.slice(0, 2)}
      </span>
      <span className="truncate text-[12px] text-white/80">{email}</span>
    </div>
  )
}

export function displayName(app: ConsoleApp): string {
  return app.name ?? app.appId
}
