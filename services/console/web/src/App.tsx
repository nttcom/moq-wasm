import { useEffect, useState } from 'react'

import {
  api,
  describeError,
  type AppWithSecret,
  type ConsoleApp,
  type ConsoleProject,
  type IssuedToken,
  type Me,
  type Member,
  type Role,
  type StreamKey,
  type StreamKeyWithSecret
} from './api'
import { MembersPage } from './members'
import {
  CreateAppModal,
  CreateProjectModal,
  DeleteAppModal,
  DeleteProjectModal,
  DeleteStreamKeyModal,
  RemoveMemberModal,
  RotateSecretModal,
  SecretModal,
  StreamKeySecretModal,
  TokenModal
} from './modals'
import { isAppPage, pageTitles, type Page, type SoonPage } from './navigation'
import { AppsPage, AuthPage, EmptyState, OverviewPage, SoonPageView, TokensPage, type TokenSummary } from './pages'
import { ProjectSettingsPage } from './projectSettings'
import { RecordingsPage } from './recordings'
import { StreamKeysPage } from './streamKeys'
import { UsagePage } from './usage'
import { displayName, Sidebar } from './Sidebar'

const docsUrl = 'https://github.com/nttcom/moq-wasm/blob/master/services/console/README.md'

type Loaded =
  { state: 'loading' } | { state: 'failed'; message: string } | { state: 'ready'; me: Me; projects: ConsoleProject[] }

type ProjectApps = { projectId: string; apps: ConsoleApp[] } | { projectId: string; error: string }

type Dialog =
  | { kind: 'createProject' }
  | { kind: 'deleteProject'; project: ConsoleProject }
  | { kind: 'removeMember'; project: ConsoleProject; member: Member; onRemoved: () => void }
  | { kind: 'create'; project: ConsoleProject }
  | { kind: 'secret'; app: ConsoleApp; secret: string; rotated: boolean }
  | { kind: 'rotate'; app: ConsoleApp }
  | { kind: 'delete'; app: ConsoleApp }
  | { kind: 'token'; issued: IssuedToken; summary: TokenSummary }
  | { kind: 'streamKeySecret'; app: ConsoleApp; created: StreamKeyWithSecret }
  | { kind: 'deleteStreamKey'; app: ConsoleApp; streamKey: StreamKey; onDeleted: () => void }

export function App() {
  const [loaded, setLoaded] = useState<Loaded>({ state: 'loading' })
  const [projectId, setProjectId] = useState<string | null>(null)
  const [projectApps, setProjectApps] = useState<ProjectApps | null>(null)
  const [appsRequest, setAppsRequest] = useState(0)
  const [currentId, setCurrentId] = useState<string | null>(localStorage.getItem('moqConsole.appId'))
  const [page, setPage] = useState<Page>('overview')
  const [dialog, setDialog] = useState<Dialog | null>(null)

  useEffect(() => {
    Promise.all([api.me(), api.listProjects()])
      .then(([me, { projects }]) => {
        setLoaded({ state: 'ready', me, projects })
        const stored = localStorage.getItem('moqConsole.projectId')
        setProjectId(projects.some((each) => each.projectId === stored) ? stored : (projects[0]?.projectId ?? null))
      })
      .catch((error: unknown) => setLoaded({ state: 'failed', message: describeError(error) }))
  }, [])

  useEffect(() => {
    if (projectId !== null) localStorage.setItem('moqConsole.projectId', projectId)
    if (currentId !== null) localStorage.setItem('moqConsole.appId', currentId)
  }, [projectId, currentId])

  useEffect(() => {
    if (projectId === null) {
      return
    }
    let stopped = false
    api
      .listApps(projectId)
      .then(({ apps }) => {
        if (stopped) return
        setProjectApps({ projectId, apps })
        setCurrentId((id) => (apps.some((app) => app.appId === id) ? id : (apps[0]?.appId ?? null)))
      })
      .catch((error: unknown) => {
        if (!stopped) setProjectApps({ projectId, error: describeError(error) })
      })
    return () => {
      stopped = true
    }
  }, [projectId, appsRequest])

  if (loaded.state !== 'ready') {
    return (
      <main className="grid min-h-screen place-items-center bg-surface text-sm">
        {loaded.state === 'loading' ? (
          <p className="text-muted">読み込んでいます…</p>
        ) : (
          <p className="text-danger">{loaded.message}</p>
        )}
      </main>
    )
  }

  const { me, projects } = loaded
  const project = projects.find((each) => each.projectId === projectId) ?? null
  const shown = projectApps?.projectId === projectId ? projectApps : null
  const apps = shown && 'apps' in shown ? shown.apps : null
  const current = apps?.find((app) => app.appId === currentId) ?? null
  const shownPage: Page = current?.demo && isAppPage(page) ? 'observability' : page
  const setProjects = (next: ConsoleProject[]) => setLoaded({ state: 'ready', me, projects: next })
  const replaceProject = (changed: ConsoleProject) =>
    setProjects(projects.map((each) => (each.projectId === changed.projectId ? changed : each)))
  const projectRenamed = (renamed: ConsoleProject) => {
    replaceProject(renamed)
    // The project's name decides whether its apps include the Demo App.
    setAppsRequest((count) => count + 1)
  }
  const setApps = (next: ConsoleApp[]) => {
    if (projectId !== null) setProjectApps({ projectId, apps: next })
  }
  const replaceApp = (app: ConsoleApp) =>
    setProjectApps((latest) =>
      latest && 'apps' in latest
        ? { ...latest, apps: latest.apps.map((existing) => (existing.appId === app.appId ? app : existing)) }
        : latest
    )

  const projectCreated = (created: ConsoleProject) => {
    setProjects([...projects, created])
    setProjectId(created.projectId)
    setPage('overview')
    setDialog(null)
  }
  const projectLeft = (left: string) => {
    const remaining = projects.filter((each) => each.projectId !== left)
    setProjects(remaining)
    setProjectId(remaining[0]?.projectId ?? null)
    setPage('overview')
    setDialog(null)
  }
  const roleChanged = (role: Role) => {
    if (project) replaceProject({ ...project, role })
  }
  const created = (inProject: string, { app, secret }: AppWithSecret) => {
    setProjectApps((latest) =>
      latest?.projectId === inProject && 'apps' in latest
        ? { projectId: inProject, apps: [...latest.apps, app] }
        : latest
    )
    // A list requested before the creation lacks the app, so request it again.
    setAppsRequest((count) => count + 1)
    setCurrentId(app.appId)
    setPage('overview')
    setDialog({ kind: 'secret', app, secret, rotated: false })
  }
  const rotated = ({ app, secret }: AppWithSecret) => {
    replaceApp(app)
    setDialog({ kind: 'secret', app, secret, rotated: true })
  }
  const deleted = (appId: string) => {
    const remaining = (apps ?? []).filter((app) => app.appId !== appId)
    setApps(remaining)
    setCurrentId(remaining[0]?.appId ?? null)
    setPage(remaining.length > 0 ? 'apps' : 'overview')
    setDialog(null)
  }
  const selectApp = (appId: string) => {
    setCurrentId(appId)
    if (!isAppPage(page)) {
      setPage('overview')
    }
  }
  const openApp = (appId: string) => {
    setCurrentId(appId)
    setPage('overview')
  }
  const startCreate = () => {
    if (project) setDialog({ kind: 'create', project })
  }
  const startCreateProject = () => setDialog({ kind: 'createProject' })
  const scoped = isAppPage(shownPage)

  return (
    <>
      <div inert={dialog !== null} className="grid min-h-screen grid-cols-[248px_1fr] bg-surface font-sans text-body">
        <div className="sticky top-0 h-screen">
          <Sidebar
            projects={projects}
            project={project}
            apps={apps ?? []}
            current={current}
            page={shownPage}
            email={me.email}
            onSelectProject={setProjectId}
            onCreateProject={startCreateProject}
            onSelectApp={selectApp}
            onNavigate={setPage}
            onCreateApp={startCreate}
          />
        </div>
        <div className="flex min-w-0 flex-col">
          <header className="flex h-16 shrink-0 items-center justify-between border-b border-line bg-white px-7">
            <nav aria-label="現在の場所" className="flex items-center gap-2 text-sm text-muted">
              <span>MoQ Console</span>
              {project && (
                <>
                  <span aria-hidden="true">›</span>
                  <span>{project.name}</span>
                </>
              )}
              {scoped && current && (
                <>
                  <span aria-hidden="true">›</span>
                  <span className="font-mono text-[13px]">{displayName(current)}</span>
                </>
              )}
              <span aria-hidden="true">›</span>
              <span className="font-bold text-strong">{pageTitles[shownPage]}</span>
            </nav>
            <a href={docsUrl} target="_blank" rel="noreferrer" className="text-[13px] text-primary hover:underline">
              ドキュメント
            </a>
          </header>
          <main key={`${shownPage}-${projectId}-${currentId}`} className="animate-fade overflow-y-auto p-7">
            <PageBody
              page={shownPage}
              email={me.email}
              relayUrl={me.relayUrl}
              project={project}
              apps={apps}
              appsError={shown && 'error' in shown ? shown.error : null}
              current={current}
              onNavigate={setPage}
              onOpenApp={openApp}
              onCreate={startCreate}
              onCreateProject={startCreateProject}
              onProjectRenamed={projectRenamed}
              onRoleChanged={roleChanged}
              onAppRenamed={replaceApp}
              onDialog={setDialog}
            />
          </main>
        </div>
      </div>
      {dialog?.kind === 'createProject' && (
        <CreateProjectModal onCreated={projectCreated} onClose={() => setDialog(null)} />
      )}
      {dialog?.kind === 'deleteProject' && (
        <DeleteProjectModal
          project={dialog.project}
          onDeleted={() => projectLeft(dialog.project.projectId)}
          onClose={() => setDialog(null)}
        />
      )}
      {dialog?.kind === 'removeMember' && (
        <RemoveMemberModal
          project={dialog.project}
          member={dialog.member}
          self={dialog.member.email === me.email}
          onRemoved={() => {
            if (dialog.member.email === me.email) {
              projectLeft(dialog.project.projectId)
              return
            }
            dialog.onRemoved()
            setDialog(null)
          }}
          onClose={() => setDialog(null)}
        />
      )}
      {dialog?.kind === 'create' && (
        <CreateAppModal
          project={dialog.project}
          onCreated={(result) => created(dialog.project.projectId, result)}
          onClose={() => setDialog(null)}
        />
      )}
      {dialog?.kind === 'secret' && (
        <SecretModal app={dialog.app} secret={dialog.secret} rotated={dialog.rotated} onClose={() => setDialog(null)} />
      )}
      {dialog?.kind === 'rotate' && (
        <RotateSecretModal app={dialog.app} onDone={rotated} onClose={() => setDialog(null)} />
      )}
      {dialog?.kind === 'delete' && (
        <DeleteAppModal app={dialog.app} onDeleted={() => deleted(dialog.app.appId)} onClose={() => setDialog(null)} />
      )}
      {dialog?.kind === 'token' && (
        <TokenModal issued={dialog.issued} summary={dialog.summary} onClose={() => setDialog(null)} />
      )}
      {dialog?.kind === 'streamKeySecret' && (
        <StreamKeySecretModal
          app={dialog.app}
          created={dialog.created}
          ingestHost={me.ingestHost}
          onClose={() => setDialog(null)}
        />
      )}
      {dialog?.kind === 'deleteStreamKey' && (
        <DeleteStreamKeyModal
          app={dialog.app}
          streamKey={dialog.streamKey}
          onDeleted={() => {
            dialog.onDeleted()
            setDialog(null)
          }}
          onClose={() => setDialog(null)}
        />
      )}
    </>
  )
}

type PageBodyProps = {
  page: Page
  email: string
  relayUrl: string | null
  project: ConsoleProject | null
  /** `null` while the project's apps load. */
  apps: ConsoleApp[] | null
  appsError: string | null
  current: ConsoleApp | null
  onNavigate: (page: Page) => void
  onOpenApp: (appId: string) => void
  onCreate: () => void
  onCreateProject: () => void
  onProjectRenamed: (project: ConsoleProject) => void
  onAppRenamed: (app: ConsoleApp) => void
  onRoleChanged: (role: Role) => void
  onDialog: (dialog: Dialog) => void
}

function PageBody({
  page,
  email,
  relayUrl,
  project,
  apps,
  appsError,
  current,
  onNavigate,
  onOpenApp,
  onCreate,
  onCreateProject,
  onProjectRenamed,
  onAppRenamed,
  onRoleChanged,
  onDialog
}: PageBodyProps) {
  if (isSoonPage(page)) {
    return <SoonPageView page={page} app={current} onShowOverview={() => onNavigate('overview')} />
  }
  if (!project) {
    return <EmptyState kind="project" onCreate={onCreateProject} />
  }
  if (page === 'members') {
    return (
      <MembersPage
        project={project}
        email={email}
        onRoleChanged={onRoleChanged}
        onRemove={(member, onRemoved) => onDialog({ kind: 'removeMember', project, member, onRemoved })}
      />
    )
  }
  if (page === 'project') {
    return (
      <ProjectSettingsPage
        project={project}
        appCount={apps?.filter((app) => !app.demo).length ?? null}
        onRenamed={onProjectRenamed}
        onDelete={() => onDialog({ kind: 'deleteProject', project })}
      />
    )
  }
  if (appsError) {
    return <p className="text-sm text-danger">{appsError}</p>
  }
  if (!apps) {
    return <p className="text-sm text-muted">読み込んでいます…</p>
  }
  if (page === 'apps') {
    return <AppsPage apps={apps} currentId={current?.appId ?? null} onOpen={onOpenApp} onCreate={onCreate} />
  }
  if (!current) {
    return <EmptyState kind="app" onCreate={onCreate} />
  }
  switch (page) {
    case 'auth':
      return <AuthPage app={current} onRotate={() => onDialog({ kind: 'rotate', app: current })} />
    case 'observability':
      return <UsagePage app={current} />
    case 'recordings':
      return <RecordingsPage app={current} relayUrl={relayUrl} />
    case 'tokens':
      return <TokensPage app={current} onIssued={(issued, summary) => onDialog({ kind: 'token', issued, summary })} />
    case 'streamKeys':
      return (
        <StreamKeysPage
          app={current}
          relayUrl={relayUrl}
          onCreated={(created) => onDialog({ kind: 'streamKeySecret', app: current, created })}
          onDelete={(streamKey, onDeleted) => onDialog({ kind: 'deleteStreamKey', app: current, streamKey, onDeleted })}
        />
      )
    default:
      return (
        <OverviewPage
          app={current}
          relayUrl={relayUrl}
          onShowAuth={() => onNavigate('auth')}
          onShowTokens={() => onNavigate('tokens')}
          onRenamed={onAppRenamed}
          onDelete={() => onDialog({ kind: 'delete', app: current })}
        />
      )
  }
}

function isSoonPage(page: Page): page is SoonPage {
  return page === 'analytics' || page === 'media' || page === 'billing'
}
