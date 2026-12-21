import { useState, type FormEvent } from 'react'

import { api, describeError, formatUnixTime, type ConsoleProject } from './api'
import { PageHeading } from './pages'
import { roleLabels } from './Sidebar'
import { Alert, Badge, Button, Card, Code, ErrorText } from './ui'

const maxNameChars = 64

type Props = {
  project: ConsoleProject
  appCount: number | null
  onRenamed: (project: ConsoleProject) => void
  onDelete: () => void
}

export function ProjectSettingsPage({ project, appCount, onRenamed, onDelete }: Props) {
  const owner = project.role === 'owner'
  return (
    <>
      <PageHeading title="プロジェクト設定" />
      <div className="flex max-w-2xl flex-col gap-4.5">
        <Card title="プロジェクト" aside={<Badge tone="info">あなたは{roleLabels[project.role]}</Badge>}>
          <div className="flex flex-col gap-4">
            {owner ? (
              <RenameForm project={project} onRenamed={onRenamed} />
            ) : (
              <div className="flex flex-col gap-1.5">
                <p className="text-xs text-muted">プロジェクト名</p>
                <p className="text-[15px] font-bold text-strong">{project.name}</p>
              </div>
            )}
            <div className="flex flex-col gap-1.5">
              <p className="text-xs text-muted">プロジェクト ID</p>
              <p>
                <Code>{project.projectId}</Code>
              </p>
            </div>
            <p className="text-xs text-subtle">作成日 {formatUnixTime(project.createdAt)}</p>
          </div>
        </Card>
        {owner ? (
          <section className="flex flex-wrap items-center justify-between gap-4 rounded-xl border border-danger-50 bg-white px-6 py-5 shadow-card">
            <div>
              <h2 className="text-[15px] font-bold text-danger">プロジェクトを削除</h2>
              <p className="mt-1 text-[13px] text-muted">
                {appCount === 0
                  ? 'プロジェクトとメンバーの一覧を削除します。元に戻せません。'
                  : 'app が残っているプロジェクトは削除できません。先に app をすべて削除してください。'}
              </p>
            </div>
            <Button variant="danger" size="sm" onClick={onDelete} disabled={appCount !== 0}>
              プロジェクトを削除
            </Button>
          </section>
        ) : (
          <Alert tone="info">プロジェクトの名前変更と削除は、プロジェクトのオーナーができます。</Alert>
        )}
      </div>
    </>
  )
}

function RenameForm({ project, onRenamed }: { project: ConsoleProject; onRenamed: (project: ConsoleProject) => void }) {
  const [name, setName] = useState(project.name)
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const trimmed = name.trim()

  const submit = async (event: FormEvent) => {
    event.preventDefault()
    setBusy(true)
    setError(null)
    try {
      onRenamed((await api.renameProject(project.projectId, trimmed)).project)
    } catch (caught) {
      setError(describeError(caught))
    } finally {
      setBusy(false)
    }
  }

  return (
    <form onSubmit={submit} className="flex flex-col gap-1.5">
      <label htmlFor="project-name" className="text-xs text-muted">
        プロジェクト名
      </label>
      <div className="flex gap-2">
        <input
          id="project-name"
          value={name}
          onChange={(event) => setName(event.target.value)}
          maxLength={maxNameChars}
          className="flex-1 rounded-lg border border-line px-3 py-2 text-sm focus-visible:outline-2 focus-visible:outline-primary"
        />
        <Button
          type="submit"
          variant="secondary"
          disabled={busy || trimmed === '' || trimmed === project.name || [...trimmed].length > maxNameChars}
        >
          保存
        </Button>
      </div>
      <ErrorText message={error} />
    </form>
  )
}
