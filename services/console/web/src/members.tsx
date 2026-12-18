import { useEffect, useState, type FormEvent } from 'react'

import { api, describeError, formatUnixTime, type ConsoleProject, type Member, type Role } from './api'
import { PageHeading } from './pages'
import { roleLabels } from './Sidebar'
import { Alert, Badge, Button, Card, ErrorText } from './ui'

const roles: Role[] = ['member', 'owner']

type Props = {
  project: ConsoleProject
  email: string
  onRoleChanged: (role: Role) => void
  onRemove: (member: Member, onRemoved: () => void) => void
}

export function MembersPage({ project, email, onRoleChanged, onRemove }: Props) {
  const [members, setMembers] = useState<Member[] | null>(null)
  const [error, setError] = useState<string | null>(null)
  const owner = project.role === 'owner'

  useEffect(() => {
    let stopped = false
    api
      .members(project.projectId)
      .then((answer) => {
        if (!stopped) setMembers(answer.members)
      })
      .catch((reason: unknown) => {
        if (!stopped) setError(describeError(reason))
      })
    return () => {
      stopped = true
    }
  }, [project.projectId])

  const replace = (member: Member) =>
    setMembers((current) => current?.map((each) => (each.email === member.email ? member : each)) ?? null)
  const changeRole = async (member: Member, role: Role) => {
    setError(null)
    try {
      const changed = (await api.changeRole(project.projectId, member.email, role)).member
      replace(changed)
      if (changed.email === email) {
        onRoleChanged(changed.role)
      }
    } catch (caught) {
      setError(describeError(caught))
    }
  }
  const remove = (member: Member) =>
    onRemove(member, () => setMembers((current) => current?.filter((each) => each.email !== member.email) ?? null))

  return (
    <>
      <PageHeading title="メンバー" subtitle="このプロジェクトの app を使える人。メールアドレスで追加します" />
      <div className="flex max-w-4xl flex-col gap-4.5">
        {owner ? (
          <AddMemberCard
            project={project}
            onAdded={(member) => setMembers((current) => [...(current ?? []), member])}
          />
        ) : (
          <Alert tone="info">メンバーの追加・削除と役割の変更は、プロジェクトのオーナーができます。</Alert>
        )}
        <Card title="メンバー一覧">
          <ErrorText message={error} />
          {members && (
            <table className="w-full border-collapse text-left text-[13px]">
              <thead>
                <tr className="border-b border-line text-[11px] font-bold tracking-[0.06em] whitespace-nowrap text-subtle uppercase">
                  <th className="py-3 pr-4">メールアドレス</th>
                  <th className="py-3 pr-4">役割</th>
                  <th className="py-3 pr-4">追加日</th>
                  {owner && (
                    <th className="py-3">
                      <span className="sr-only">操作</span>
                    </th>
                  )}
                </tr>
              </thead>
              <tbody>
                {members.map((member) => (
                  <tr key={member.email} className="border-b border-divider last:border-b-0">
                    <td className="py-3.5 pr-4 font-mono text-strong">
                      {member.email}
                      {member.email === email && <span className="ml-2 font-sans text-[11px] text-subtle">あなた</span>}
                    </td>
                    <td className="py-3.5 pr-4">
                      {owner ? (
                        <select
                          aria-label={`${member.email} の役割`}
                          value={member.role}
                          onChange={(event) => changeRole(member, event.target.value as Role)}
                          className="rounded-lg border border-line bg-white px-2.5 py-1.5 text-[13px] focus-visible:outline-2 focus-visible:outline-primary"
                        >
                          {roles.map((role) => (
                            <option key={role} value={role}>
                              {roleLabels[role]}
                            </option>
                          ))}
                        </select>
                      ) : (
                        <Badge tone={member.role === 'owner' ? 'info' : 'neutral'}>{roleLabels[member.role]}</Badge>
                      )}
                    </td>
                    <td className="py-3.5 pr-4 whitespace-nowrap text-muted">{formatUnixTime(member.addedAt)}</td>
                    {owner && (
                      <td className="py-3.5 text-right">
                        <Button variant="ghost" size="sm" onClick={() => remove(member)}>
                          外す
                        </Button>
                      </td>
                    )}
                  </tr>
                ))}
              </tbody>
            </table>
          )}
        </Card>
      </div>
    </>
  )
}

function AddMemberCard({ project, onAdded }: { project: ConsoleProject; onAdded: (member: Member) => void }) {
  const [email, setEmail] = useState('')
  const [role, setRole] = useState<Role>('member')
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)

  const submit = async (event: FormEvent) => {
    event.preventDefault()
    setBusy(true)
    setError(null)
    try {
      onAdded((await api.addMember(project.projectId, email.trim(), role)).member)
      setEmail('')
    } catch (caught) {
      setError(describeError(caught))
    } finally {
      setBusy(false)
    }
  }

  return (
    <Card title="メンバーを追加">
      <form onSubmit={submit} className="flex flex-col gap-3">
        <div className="flex flex-wrap items-end gap-3">
          <label className="flex min-w-64 flex-1 flex-col gap-1.5">
            <span className="text-[13px] font-bold text-strong">メールアドレス</span>
            <input
              type="email"
              value={email}
              onChange={(event) => setEmail(event.target.value)}
              placeholder="someone@example.com"
              className="rounded-lg border border-line px-3 py-2 text-sm focus-visible:outline-2 focus-visible:outline-primary"
            />
          </label>
          <label className="flex flex-col gap-1.5">
            <span className="text-[13px] font-bold text-strong">役割</span>
            <select
              value={role}
              onChange={(event) => setRole(event.target.value as Role)}
              className="rounded-lg border border-line bg-white px-3 py-2 text-sm focus-visible:outline-2 focus-visible:outline-primary"
            >
              {roles.map((each) => (
                <option key={each} value={each}>
                  {roleLabels[each]}
                </option>
              ))}
            </select>
          </label>
          <Button type="submit" icon="plus" disabled={busy || email.trim() === ''}>
            追加
          </Button>
        </div>
        <span className="text-xs leading-relaxed text-muted">
          メールは送られません。追加した人は、次にコンソールを開いたときからこのプロジェクトを使えます。オーナーはメンバーの管理とプロジェクトの名前変更・削除もできます。
        </span>
        <ErrorText message={error} />
      </form>
    </Card>
  )
}
