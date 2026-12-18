import type { FleetTeamStatusKind } from '../utils/teams'
import type {
  FleetTeamCancelInvitePayload,
  FleetTeamDiscoverPayload,
  FleetTeamJob,
  FleetTeamJobResponse,
  FleetTeamJobResult,
  FleetTeamMemberTarget,
  FleetTeamMotherCreatePayload,
  FleetTeamMotherRecoverPayload,
  FleetTeamMotherUpdatePayload,
  FleetTeamState,
  FleetTeamTeam,
} from '@/api'
import type { RequestOptions } from '@/api/request'

import { useIntervalFn, useTimestamp } from '@vueuse/core'
import { computed, onBeforeUnmount, onMounted, shallowRef, watch } from 'vue'
import {
  fleetTeamBatchRemoveMembers,
  fleetTeamCancelInvite,
  fleetTeamCancelJob,
  fleetTeamCheckAll,
  fleetTeamCheckMother,
  fleetTeamClearMembers,
  fleetTeamCreateMother,
  fleetTeamDeleteMother,
  fleetTeamDiscover,
  fleetTeamFillAll,
  fleetTeamFillMother,
  fleetTeamGatewaySync,
  fleetTeamGetJob,
  fleetTeamGetJobs,
  fleetTeamGetState,
  fleetTeamKickChild,
  fleetTeamNormalizeOwners,
  fleetTeamPromoteMembers,
  fleetTeamRecoverMother,
  fleetTeamRefillAll,
  fleetTeamRefillMother,
  fleetTeamSyncMother,
  fleetTeamTransfer,
  fleetTeamUpdateMother,
} from '@/api'
import { useAsyncAction } from '@/composables/useAsyncAction'
import { useRequestState } from '@/composables/useRequestState'
import { locale, t } from '@/i18n'
import { notification as ZNotification } from '@/plugins/notification'
import { useFleetPages } from '@/stores/modules/fleet-pages'
import { formatFleetTeamDateTime } from '../utils/format'
import {
  fleetTeamDisplayName,
  fleetTeamOwnerEmails,
  fleetTeamWorkspaceId,
  isSkippedManagementJob,
  managementIssue,
  managementSkipTimes,
  refillBatchCounts,
  skippedManagementJobCount,
  spaceStatus,
} from '../utils/teams'

const JOB_POLL_INTERVAL_MS = 2000
// 批量任务逐项顺序执行，几百个账号的登录会持续数小时
const JOB_POLL_TIMEOUT_MS = 12 * 60 * 60 * 1000
const JOB_MAX_POLL_ROUNDS = Math.ceil(JOB_POLL_TIMEOUT_MS / JOB_POLL_INTERVAL_MS)
const STATE_REFRESH_INTERVAL_MS = 4000
const JOB_WAIT_TIMEOUT_MS = 15 * 60 * 1000

interface JobWaiter {
  resolve: (job: FleetTeamJob) => void
  reject: (error: Error) => void
  timer: ReturnType<typeof setTimeout>
}

export function useFleetTeams() {
  const now = useTimestamp({
    scheduler: tick => useIntervalFn(tick, 1000),
  })
  const cache = useFleetPages()
  const state = shallowRef<FleetTeamState | null>(cache.overview() ?? null)
  const detailLoading = shallowRef(false)
  const stateRequest = useRequestState()
  const loading = stateRequest.loading
  const loadError = stateRequest.error

  const search = shallowRef('')
  const statusFilter = shallowRef<'all' | FleetTeamStatusKind>('all')
  const page = shallowRef(1)
  const pageSize = shallowRef(20)

  const showEditor = shallowRef(false)
  const editingMotherId = shallowRef<string | null>(null)
  const showDiscover = shallowRef(false)
  const showRecover = shallowRef(false)
  const recoverMotherId = shallowRef<string | null>(null)
  const showTransfer = shallowRef(false)
  const showDetail = shallowRef(false)
  const selectedTeamId = shallowRef<string | null>(null)
  const showTaskPanel = shallowRef(false)
  const discoverJobId = shallowRef<string | null>(null)
  const showRefillAll = shallowRef(false)
  const showRefillTeam = shallowRef(false)
  const pendingRefillTeam = shallowRef<FleetTeamTeam | null>(null)
  const showDeleteTeam = shallowRef(false)
  const pendingDeleteTeams = shallowRef<FleetTeamTeam[]>([])
  const checkedIds = shallowRef(new Set<string>())

  const jobs = shallowRef<FleetTeamJob[]>([])
  const jobsLoading = shallowRef(false)
  const activeJobIds = shallowRef<Set<string>>(new Set())
  const cancellingJobIds = shallowRef<Set<string>>(new Set())
  const announcedJobIds = new Set<string>()
  const jobWaiters = new Map<string, JobWaiter[]>()
  const submittingKeys = shallowRef<Set<string>>(new Set())

  let disposed = false
  let pollTimer: ReturnType<typeof setInterval> | undefined
  let polling = false
  let pollRounds = 0
  let lastStateRefreshAt = 0

  const saveAction = useAsyncAction()
  const deleteAction = useAsyncAction()
  const saving = saveAction.loading
  const deleting = deleteAction.loading
  const actionBusy = computed(() => deleting.value || submittingKeys.value.size > 0)
  const activeJobCount = computed(() => activeJobIds.value.size)

  const teams = computed(() => state.value?.teams || [])
  const mothers = computed(() => state.value?.mothers || [])
  const children = computed(() => state.value?.children || [])
  const mothersById = computed(() => new Map(mothers.value.map(mother => [mother.id, mother])))

  const managementSkips = computed(() => managementSkipTimes(jobs.value))

  function teamManagementIssue(team: FleetTeamTeam) {
    return managementIssue(mothersById.value.get(team.id) ?? null, team, managementSkips.value)
  }

  const filteredTeams = computed(() => {
    const keyword = search.value.trim().toLowerCase()
    return teams.value.filter((team) => {
      const mother = mothersById.value.get(team.id)
      if (statusFilter.value !== 'all' && spaceStatus(team, mother, !!teamManagementIssue(team), now.value) !== statusFilter.value)
        return false
      if (!keyword)
        return true
      const haystack = [
        fleetTeamDisplayName(team, mother),
        team.name,
        team.displayName,
        team.teamId,
        fleetTeamWorkspaceId(team, mother),
        ...fleetTeamOwnerEmails(team, mother),
        ...(team.memberEmails || (team.currentAccounts || []).map(account => account.email)),
        mother?.email,
        mother?.name,
      ]
      return haystack.some(value => value?.toLowerCase().includes(keyword))
    })
  })

  const checkedTeams = computed(() => filteredTeams.value.filter(team => checkedIds.value.has(team.id)))
  const allChecked = computed(() => filteredTeams.value.length > 0 && checkedTeams.value.length === filteredTeams.value.length)

  function toggleTeam(id: string) {
    const next = new Set(checkedIds.value)
    if (next.has(id))
      next.delete(id)
    else
      next.add(id)
    checkedIds.value = next
  }

  function toggleFiltered() {
    checkedIds.value = allChecked.value
      ? new Set()
      : new Set(filteredTeams.value.map(team => team.id))
  }

  watch(filteredTeams, () => {
    if (checkedTeams.value.length !== checkedIds.value.size)
      checkedIds.value = new Set(checkedTeams.value.map(team => team.id))
  })

  const total = computed(() => filteredTeams.value.length)
  const totalPages = computed(() => Math.max(1, Math.ceil(total.value / pageSize.value)))
  const pageTeams = computed(() => {
    const start = (page.value - 1) * pageSize.value
    return filteredTeams.value.slice(start, start + pageSize.value)
  })
  const pagination = computed(() => ({
    currentPage: page.value,
    pageSize: pageSize.value,
    total: total.value,
  }))

  const selectedTeam = computed(() => {
    const id = selectedTeamId.value
    if (!id)
      return null
    return teams.value.find(team => team.id === id) || null
  })
  const selectedMother = computed(() => selectedTeam.value
    ? mothersById.value.get(selectedTeam.value.id) || null
    : null)
  const editingMother = computed(() => editingMotherId.value
    ? mothersById.value.get(editingMotherId.value) || null
    : null)
  const recoverMother = computed(() => recoverMotherId.value
    ? mothersById.value.get(recoverMotherId.value) || null
    : null)
  const discoverJob = computed(() => discoverJobId.value
    ? jobs.value.find(job => job.id === discoverJobId.value) || null
    : null)

  async function loadState(silent = false, pollingSnapshot = false) {
    const requestId = stateRequest.start(silent)
    const revision = cache.revision()
    const detailTeamId = selectedTeamId.value ?? undefined
    detailLoading.value = Boolean(detailTeamId && !selectedTeam.value?.currentAccounts)
    const options: RequestOptions = {
      signal: stateRequest.signal,
      silent,
    }
    try {
      const next = await fleetTeamGetState({
        includeHistory: false,
        view: 'overview',
        detailTeamId,
        polling: pollingSnapshot,
      }, options)
      if (!stateRequest.isCurrent(requestId))
        return
      state.value = next
      if (!next.mothers.some(mother => mother.gateway?.stale))
        cache.saveOverview(next, revision)
      if (detailTeamId && !selectedTeam.value)
        closeDetail()
    }
    catch (error) {
      if (stateRequest.isCurrent(requestId) && detailLoading.value) {
        closeDetail()
        ZNotification.error({
          message: t('fleetTeams.empty.loadFailed'),
        })
      }
      stateRequest.fail(requestId, error, silent)
    }
    finally {
      if (stateRequest.isCurrent(requestId))
        detailLoading.value = false
      stateRequest.finish(requestId)
    }
  }

  async function loadJobs(silent = true) {
    if (!silent)
      jobsLoading.value = true
    try {
      const result = await fleetTeamGetJobs({ silent })
      if (disposed)
        return
      const nextJobs = Array.isArray(result.jobs)
        ? result.jobs
        : []
      const previousActive = new Set(activeJobIds.value)
      const nextActive = new Set(nextJobs.filter(isJobActive).map(job => job.id))
      jobs.value = nextJobs
      activeJobIds.value = nextActive
      for (const job of nextJobs) {
        if (isJobActive(job))
          continue
        resolveJobWaiters(job)
        if (previousActive.has(job.id) || announcedJobIds.has(job.id))
          completeJob(job)
      }
      if (previousActive.size > 0 && nextActive.size === 0)
        void loadState(true)
      ensurePolling()
    }
    catch {}
    finally {
      if (!silent)
        jobsLoading.value = false
    }
  }

  function upsertJob(job: FleetTeamJob) {
    const current = jobs.value
    const index = current.findIndex(item => item.id === job.id)
    if (index >= 0) {
      const next = [...current]
      next[index] = job
      jobs.value = next
    }
    else {
      jobs.value = [job, ...current]
    }
    if (isJobActive(job)) {
      activeJobIds.value = new Set(activeJobIds.value).add(job.id)
      ensurePolling()
    }
    else {
      const next = new Set(activeJobIds.value)
      next.delete(job.id)
      activeJobIds.value = next
    }
  }

  function registerJob(job: FleetTeamJob, announce: boolean) {
    if (announce)
      announcedJobIds.add(job.id)
    upsertJob(job)
    if (!isJobActive(job))
      completeJob(job)
  }

  function completeJob(job: FleetTeamJob) {
    resolveJobWaiters(job)
    if (announcedJobIds.delete(job.id)) {
      const label = job.label || job.kind
      if (isSkippedManagementJob(job)) {
        const skippedCount = skippedManagementJobCount(job)
        const batchSkipped = skippedCount !== null && skippedCount > 0
        const notice = batchSkipped
          ? t('fleetTeams.jobs.skippedManagementTeamsNotice', { label, count: skippedCount })
          : t('fleetTeams.jobs.skippedManagementNotice', { label })
        const detail = completionDetail(job, notice, batchSkipped)
        ZNotification.warning({
          message: detail
            ? `${notice} · ${detail}`
            : notice,
        })
      }
      else if (job.status === 'failed') {
        const error = job.error || job.result?.message || t('fleetTeams.jobs.unknownError')
        const detail = completionDetail(job, error)
        ZNotification.error({
          message: detail
            ? t('fleetTeams.jobs.failedDetailNotice', { label, error, detail })
            : t('fleetTeams.jobs.failedNotice', { label, error }),
        })
      }
      else {
        const warning = completedWarning(job)
        const resultMessage = typeof job.result?.message === 'string'
          ? job.result.message.trim()
          : ''
        if (warning) {
          const detail = completionDetail(job, warning)
          ZNotification.warning({
            message: t('fleetTeams.jobs.warningNotice', {
              label,
              warning: detail
                ? `${warning} · ${detail}`
                : warning,
            }),
          })
        }
        else if (job.kind === 'gateway-sync' && resultMessage) {
          const detail = completionDetail(job)
          ZNotification.success({
            message: detail
              ? `${resultMessage} · ${detail}`
              : resultMessage,
          })
        }
        else {
          const detail = completionDetail(job)
          if (detail) {
            ZNotification.success({
              message: t('fleetTeams.jobs.completedDetailNotice', {
                label,
                detail,
              }),
            })
          }
          else {
            ZNotification.success({
              message: t('fleetTeams.jobs.completedNotice', { label }),
            })
          }
        }
      }
    }
    cache.invalidate()
    void loadState(true)
  }

  function resolveJobWaiters(job: FleetTeamJob) {
    const waiters = jobWaiters.get(job.id)
    if (!waiters)
      return
    jobWaiters.delete(job.id)
    for (const waiter of waiters) {
      clearTimeout(waiter.timer)
      waiter.resolve(job)
    }
  }

  function rejectJobWaiters(id: string, error: Error) {
    const waiters = jobWaiters.get(id)
    if (!waiters)
      return
    jobWaiters.delete(id)
    for (const waiter of waiters) {
      clearTimeout(waiter.timer)
      waiter.reject(error)
    }
  }

  function waitForJob(id: string) {
    const existing = jobs.value.find(job => job.id === id)
    if (existing && !isJobActive(existing))
      return Promise.resolve(existing)
    return new Promise<FleetTeamJob>((resolve, reject) => {
      const waiter: JobWaiter = {
        resolve,
        reject,
        timer: setTimeout(() => {
          rejectJobWaiters(id, new Error(t('fleetTeams.errors.jobTimeout')))
        }, JOB_WAIT_TIMEOUT_MS),
      }
      jobWaiters.set(id, [
        ...(jobWaiters.get(id) || []),
        waiter,
      ])
      ensurePolling()
    })
  }

  function ensurePolling() {
    if (disposed || pollTimer || activeJobIds.value.size === 0)
      return
    pollRounds = 0
    pollTimer = setInterval(() => void pollActiveJobs(), JOB_POLL_INTERVAL_MS)
  }

  function stopPolling() {
    if (!pollTimer)
      return
    clearInterval(pollTimer)
    pollTimer = undefined
  }

  async function pollActiveJobs() {
    if (polling || disposed)
      return
    if (activeJobIds.value.size === 0) {
      stopPolling()
      return
    }
    pollRounds += 1
    if (pollRounds > JOB_MAX_POLL_ROUNDS) {
      stopPolling()
      const error = new Error(t('fleetTeams.errors.jobTimeout'))
      for (const id of activeJobIds.value)
        rejectJobWaiters(id, error)
      ZNotification.warning({
        message: t('fleetTeams.errors.jobTimeout'),
      })
      return
    }
    polling = true
    try {
      const ids = [...activeJobIds.value]
      for (const id of ids) {
        if (disposed || !activeJobIds.value.has(id))
          continue
        try {
          const job = await fleetTeamGetJob(id, { silent: true })
          if (disposed)
            return
          const wasActive = activeJobIds.value.has(job.id)
          upsertJob(job)
          if (wasActive && !isJobActive(job))
            completeJob(job)
        }
        catch {}
      }
      if (activeJobIds.value.size === 0) {
        stopPolling()
        void loadJobs(true)
        return
      }
      if (Date.now() - lastStateRefreshAt >= STATE_REFRESH_INTERVAL_MS) {
        lastStateRefreshAt = Date.now()
        void loadState(true, true)
      }
    }
    finally {
      polling = false
    }
  }

  async function submitJob<TResult extends FleetTeamJobResult = FleetTeamJobResult>(
    key: string,
    request: () => Promise<FleetTeamJobResponse<TResult>>,
    options: { notifySubmitted?: boolean, announce?: boolean, openTasks?: boolean } = {},
  ) {
    if (submittingKeys.value.has(key))
      return null
    submittingKeys.value = new Set(submittingKeys.value).add(key)
    try {
      cache.invalidate()
      const response = await request()
      const job = response.job as FleetTeamJob
      registerJob(job, options.announce !== false)
      if (options.notifySubmitted !== false) {
        ZNotification.success({
          message: t('fleetTeams.feedback.jobSubmitted'),
        })
      }
      if (options.openTasks)
        showTaskPanel.value = true
      return job
    }
    catch {
      return null
    }
    finally {
      const next = new Set(submittingKeys.value)
      next.delete(key)
      submittingKeys.value = next
    }
  }

  async function cancelJob(id: string) {
    if (cancellingJobIds.value.has(id))
      return
    cancellingJobIds.value = new Set(cancellingJobIds.value).add(id)
    try {
      const job = await fleetTeamCancelJob(id)
      if (disposed)
        return
      const wasActive = activeJobIds.value.has(job.id)
      upsertJob(job)
      if (wasActive && !isJobActive(job))
        completeJob(job)
    }
    catch {}
    finally {
      const next = new Set(cancellingJobIds.value)
      next.delete(id)
      cancellingJobIds.value = next
    }
  }

  async function runDiscover(payload: FleetTeamDiscoverPayload) {
    const job = await submitJob('discover-team', () => fleetTeamDiscover(payload), {
      notifySubmitted: false,
      announce: false,
    })
    if (!job)
      return null
    discoverJobId.value = job.id
    return await waitForJob(job.id)
  }

  async function saveMother(
    payload: FleetTeamMotherCreatePayload | FleetTeamMotherUpdatePayload,
  ) {
    return saveAction.run(async () => {
      cache.invalidate()
      const motherId = editingMotherId.value
      if (motherId)
        await fleetTeamUpdateMother(motherId, payload as FleetTeamMotherUpdatePayload)
      else
        await fleetTeamCreateMother(payload as FleetTeamMotherCreatePayload)
      await loadState(true)
      showEditor.value = false
      ZNotification.success({
        message: motherId
          ? t('fleetTeams.feedback.teamUpdated')
          : t('fleetTeams.feedback.teamCreated'),
      })
      return true
    })
  }

  async function confirmDeleteTeam() {
    const targets = pendingDeleteTeams.value
    if (!targets.length || deleting.value)
      return
    await deleteAction.run(async () => {
      const removed = new Set<string>()
      const failures: string[] = []
      cache.invalidate()
      for (const team of targets) {
        try {
          const result = await fleetTeamDeleteMother(team.id, { silent: true })
          if (result.ok === false || result.deleted?.id !== team.id)
            throw new Error(t('fleetTeams.feedback.deleteUnconfirmed'))
          removed.add(team.id)
        }
        catch (error) {
          const reason = error instanceof Error
            ? error.message
            : t('fleetTeams.jobs.unknownError')
          failures.push([fleetTeamDisplayName(team, mothersById.value.get(team.id)) || team.id, reason].join(' · '))
        }
      }
      checkedIds.value = new Set([...checkedIds.value].filter(id => !removed.has(id)))
      if (selectedTeamId.value && removed.has(selectedTeamId.value))
        closeDetail()
      cache.invalidate()
      if (state.value) {
        state.value = {
          ...state.value,
          teams: teams.value.filter(team => !removed.has(team.id)),
          mothers: mothers.value.filter(mother => !removed.has(mother.id)),
        }
      }
      await loadState(true)
      showDeleteTeam.value = false
      pendingDeleteTeams.value = []
      if (failures.length) {
        ZNotification.error({
          message: t('fleetTeams.feedback.deleteFailed', { removed: removed.size, failed: failures.length, reason: failures[0] }),
        })
      }
      else {
        ZNotification.success({
          message: t('fleetTeams.feedback.deletedCount', { count: removed.size }),
        })
      }
    })
  }

  async function checkAllTeams() {
    return submitJob('maintenance-check-all', () => fleetTeamCheckAll(), { announce: true })
  }

  async function syncGateway() {
    return submitJob('gateway-sync', () => fleetTeamGatewaySync(), { announce: true })
  }

  async function confirmRefillAll() {
    if (!await submitJob('maintenance-refill-all', () => fleetTeamRefillAll(), { announce: true }))
      return
    showRefillAll.value = false
  }

  async function fillAllTeams() {
    return submitJob('maintenance-fill-all', () => fleetTeamFillAll(), { announce: true })
  }

  async function checkTeam(teamId: string) {
    return submitJob(`check:${teamId}`, () => fleetTeamCheckMother(teamId), { announce: true })
  }

  async function syncTeam(teamId: string, options: { notifySubmitted?: boolean } = {}) {
    return submitJob(
      `sync:${teamId}`,
      () => fleetTeamSyncMother(teamId, { allowCredentialLogin: true }),
      { announce: true, notifySubmitted: options.notifySubmitted },
    )
  }

  async function confirmRefillTeam() {
    const team = pendingRefillTeam.value
    if (!team)
      return
    const job = await submitJob(`refill:${team.id}`, () => fleetTeamRefillMother(team.id), { announce: true })
    if (!job)
      return
    showRefillTeam.value = false
    pendingRefillTeam.value = null
  }

  async function fillTeam(teamId: string) {
    return submitJob(`fill:${teamId}`, () => fleetTeamFillMother(teamId), { announce: true })
  }

  async function recoverTeam(payload: FleetTeamMotherRecoverPayload) {
    const motherId = recoverMotherId.value
    if (!motherId)
      return false
    const job = await submitJob(`recover:${motherId}`, () => fleetTeamRecoverMother(motherId, payload), { announce: true })
    if (!job)
      return false
    showRecover.value = false
    recoverMotherId.value = null
    return true
  }

  async function promoteMembers(teamId: string, ids: string[]) {
    return submitJob(`promote:${teamId}`, () => fleetTeamPromoteMembers(teamId, ids), { announce: true })
  }

  async function normalizeOwners(teamId: string) {
    return submitJob(`normalize:${teamId}`, () => fleetTeamNormalizeOwners(teamId), { announce: true })
  }

  async function removeTeamMember(teamId: string, target: FleetTeamMemberTarget) {
    if (target.childId) {
      return submitJob(
        `remove:${teamId}:${target.childId}`,
        () => fleetTeamKickChild(target.childId || '', { reason: 'manual', retryAfter: null }),
        { announce: true },
      )
    }
    return batchRemoveMembers(teamId, [target])
  }

  async function batchRemoveMembers(teamId: string, members: FleetTeamMemberTarget[]) {
    return submitJob(
      `batch-remove:${teamId}`,
      () => fleetTeamBatchRemoveMembers({ motherId: teamId, members, reason: 'manual' }),
      { announce: true },
    )
  }

  async function cancelInvite(childId: string, payload: FleetTeamCancelInvitePayload = {}) {
    return submitJob(
      `cancel-invite:${childId}`,
      () => fleetTeamCancelInvite(childId, payload),
      { announce: true },
    )
  }

  async function clearTeamMembers(teamId: string) {
    return submitJob(
      `clear:${teamId}`,
      () => fleetTeamClearMembers({
        motherIds: [teamId],
        reason: 'bulk_clear_all_members',
        confirm: true,
      }),
      { announce: true },
    )
  }

  async function submitTransfer(motherId: string, childId: string) {
    const job = await submitJob(
      'team-transfer',
      () => fleetTeamTransfer({ motherId, childId, confirm: true }),
      { announce: true, openTasks: true },
    )
    if (!job)
      return false
    showTransfer.value = false
    return true
  }

  let snapshotTimer: ReturnType<typeof setInterval> | undefined

  function refreshVisibleSnapshot() {
    if (!disposed && !document.hidden && !loading.value && !polling && !activeJobIds.value.size)
      void loadState(true)
  }

  function openDetail(team: FleetTeamTeam) {
    selectedTeamId.value = team.id
    showDetail.value = true
    void loadState(true, true)
  }

  function closeDetail() {
    showDetail.value = false
    selectedTeamId.value = null
    detailLoading.value = false
    stateRequest.invalidate()
    if (state.value) {
      state.value = {
        ...state.value,
        children: [],
        teams: state.value.teams.map(team => ({ ...team, currentAccounts: undefined })),
      }
    }
  }

  function openCreateTeam() {
    editingMotherId.value = null
    showEditor.value = true
  }

  function openDiscoverTeam() {
    discoverJobId.value = null
    showDiscover.value = true
  }

  function openEditTeam(team: FleetTeamTeam) {
    editingMotherId.value = team.id
    showEditor.value = true
  }

  function openRecoverTeam(teamId: string) {
    recoverMotherId.value = teamId
    showRecover.value = true
  }

  function requestDeleteTeam(team?: FleetTeamTeam) {
    pendingDeleteTeams.value = team
      ? [team]
      : checkedTeams.value.slice()
    if (!pendingDeleteTeams.value.length)
      return
    showDeleteTeam.value = true
  }

  function requestRefillTeam(team: FleetTeamTeam) {
    pendingRefillTeam.value = team
    showRefillTeam.value = true
  }

  function openTaskPanel() {
    showTaskPanel.value = true
  }

  function refreshCurrent() {
    void Promise.all([
      loadState(),
      loadJobs(true),
    ])
  }

  function handlePageChange(nextPage: number) {
    page.value = nextPage
  }

  function handlePageSizeChange(nextPageSize: number) {
    pageSize.value = nextPageSize
    page.value = 1
  }

  function isSubmitting(key: string) {
    return submittingKeys.value.has(key)
  }

  watch([search, statusFilter], () => {
    checkedIds.value = new Set()
    page.value = 1
  })
  watch(totalPages, (value) => {
    if (page.value > value)
      page.value = Math.max(1, value)
  })
  watch(showTaskPanel, (open) => {
    if (open)
      void loadJobs(false)
  })

  onMounted(() => {
    document.addEventListener('visibilitychange', refreshVisibleSnapshot)
    snapshotTimer = setInterval(refreshVisibleSnapshot, 60_000)
    void loadState(Boolean(state.value), true)
    void loadJobs(true)
  })

  onBeforeUnmount(() => {
    disposed = true
    document.removeEventListener('visibilitychange', refreshVisibleSnapshot)
    clearInterval(snapshotTimer)
    stopPolling()
    const error = new Error(t('fleetTeams.errors.canceled'))
    for (const waiters of jobWaiters.values()) {
      for (const waiter of waiters) {
        clearTimeout(waiter.timer)
        waiter.reject(error)
      }
    }
    jobWaiters.clear()
  })

  return {
    now,
    state,
    teams,
    mothers,
    children,
    loading,
    loadError,
    search,
    statusFilter,
    page,
    pageSize,
    pageTeams,
    teamManagementIssue,
    pagination,
    filteredTeams,
    selectedTeam,
    detailLoading,
    selectedMother,
    editingMother,
    editingMotherId,
    recoverMother,
    discoverJob,
    jobs,
    jobsLoading,
    activeJobCount,
    cancellingJobIds,
    actionBusy,
    saving,
    deleting,
    showEditor,
    showDiscover,
    showRecover,
    showTransfer,
    showDetail,
    showTaskPanel,
    showRefillAll,
    showRefillTeam,
    pendingRefillTeam,
    showDeleteTeam,
    pendingDeleteTeams,
    checkedIds,
    checkedTeams,
    allChecked,
    toggleFiltered,
    toggleTeam,
    loadState,
    loadJobs,
    refreshCurrent,
    saveMother,
    confirmDeleteTeam,
    checkAllTeams,
    syncGateway,
    confirmRefillAll,
    fillAllTeams,
    checkTeam,
    syncTeam,
    confirmRefillTeam,
    fillTeam,
    recoverTeam,
    promoteMembers,
    normalizeOwners,
    removeTeamMember,
    batchRemoveMembers,
    cancelInvite,
    clearTeamMembers,
    submitTransfer,
    runDiscover,
    cancelJob,
    openDetail,
    closeDetail,
    openCreateTeam,
    openDiscoverTeam,
    openEditTeam,
    openRecoverTeam,
    requestDeleteTeam,
    requestRefillTeam,
    openTaskPanel,
    handlePageChange,
    handlePageSizeChange,
    isSubmitting,
  }
}

function isJobActive(job: FleetTeamJob) {
  return job.status === 'queued' || job.status === 'running'
}

function completedWarning(job: FleetTeamJob) {
  if (job.result?.warning)
    return job.result.warning
  const counts = refillBatchCounts(job)
  if (counts && (job.partial || counts.skipped || counts.failed || counts.partial))
    return job.error || job.result?.message || t('fleetTeams.jobs.partial')
  if (job.partial)
    return job.error || job.result?.message || t('fleetTeams.jobs.unknownError')
  const resultStatus = job.result && typeof job.result === 'object'
    ? (job.result as Record<string, unknown>).status
    : undefined
  return resultStatus === 'partial'
    ? job.result?.message || t('fleetTeams.jobs.unknownError')
    : ''
}

function completionDetail(job: FleetTeamJob, contextText = '', omitSkippedTeams = false) {
  const result = asObject(job.result)
  if (!result)
    return ''
  const parts: string[] = []
  const counts = refillBatchCounts(job)
  if (counts)
    parts.push(t('fleetTeams.jobs.refillSummary', counts))
  const releases = releaseOutcomeCounts(result, job.kind)
  if (releases.returned > 0)
    parts.push(t('fleetTeams.jobs.releasedReturned', { count: releases.returned }))
  if (releases.disabled > 0)
    parts.push(t('fleetTeams.jobs.releasedDisabled', { count: releases.disabled }))
  if (releases.deleted > 0)
    parts.push(t('fleetTeams.jobs.releasedDeleted', { count: releases.deleted }))
  if (releases.absent > 0)
    parts.push(t('fleetTeams.jobs.releasedAbsent', { count: releases.absent }))
  if (releases.banUnconfirmed > 0)
    parts.push(t('fleetTeams.jobs.banUnconfirmed', { count: releases.banUnconfirmed }))
  const gatewayFailed = numberValue(result.gatewayFailed) ?? 0
  const releaseFailedCount = releases.failed > 0
    ? releases.failed
    : Math.max(0, gatewayFailed)
  if (releaseFailedCount > 0 && !contextText.includes('网关账号未处理'))
    parts.push(t('fleetTeams.jobs.releaseFailed', { count: releaseFailedCount }))
  const gateway = asObject(result.gateway)
  const deleted = numberValue(gateway?.deleted) ?? numberValue(result.deleted) ?? 0
  if (releases.total === 0 && deleted > 0)
    parts.push(t('fleetTeams.jobs.gatewayDeleted', { count: deleted }))
  const retries = gatewayRetryCounts(result, job.kind)
  if (retries.attempted > 0 || retries.released > 0 || retries.failed > 0) {
    parts.push(t('fleetTeams.jobs.gatewayRetried', {
      attempted: retries.attempted || retries.released + retries.failed,
      released: retries.released,
      failed: retries.failed,
    }))
  }
  if (retries.remaining > 0)
    parts.push(t('fleetTeams.jobs.gatewayRetryRemaining', { count: retries.remaining }))
  const backfill = gatewayBackfillCounts(result, job.kind)
  if (backfill.adopted > 0)
    parts.push(t('fleetTeams.jobs.gatewayAdopted', { count: backfill.adopted }))
  if (backfill.relogin > 0)
    parts.push(t('fleetTeams.jobs.gatewayRelogin', { count: backfill.relogin }))
  const seatSources = collectSeatSources(result)
  if (seatSources.admin)
    parts.push(t('fleetTeams.jobs.seatSourceAdmin'))
  if (seatSources.cached) {
    const time = formatFleetTeamDateTime(seatSources.snapshotAt, String(locale.value))
    parts.push(time
      ? t('fleetTeams.jobs.seatSourceCachedAt', { time })
      : t('fleetTeams.jobs.seatSourceCached'))
  }
  if (job.kind === 'gateway-sync') {
    const resultMessage = stringValue(result.message)
    const poolError = asObject(result.poolError)
    if (poolError) {
      const reason = stringValue(poolError.message)
        || stringValue(poolError.code)
        || t('fleetTeams.jobs.unknownError')
      if (!resultMessage.includes(reason))
        parts.push(t('fleetTeams.jobs.gatewayPoolSyncFailed', { reason }))
    }
    const pendingReleaseFailed = numberValue(result.pendingReleaseFailed) ?? 0
    if (pendingReleaseFailed > 0 && !resultMessage.includes('待释放失败'))
      parts.push(t('fleetTeams.jobs.gatewayPendingReleaseTeams', { count: pendingReleaseFailed }))
  }
  const admin = asObject(result.admin)
  const adminEmail = typeof admin?.email === 'string'
    ? admin.email.trim()
    : ''
  if (admin?.action === 'promoted' && adminEmail)
    parts.push(t('fleetTeams.jobs.adminAssigned', { email: adminEmail }))
  const adminsReplaced = numberValue(result.adminsReplaced) ?? 0
  if (adminsReplaced > 0)
    parts.push(t('fleetTeams.jobs.adminsReplaced', { count: adminsReplaced }))
  const skipped = skippedTeamCount(result, job.kind)
  if (skipped > 0 && !omitSkippedTeams && !counts)
    parts.push(t('fleetTeams.jobs.skippedTeams', { count: skipped }))
  const oldOwnerPool = asObject(result.poolAccount)
  if (oldOwnerPool) {
    const groupName = stringValue(oldOwnerPool.groupName)
    if (oldOwnerPool.ok === true) {
      parts.push(
        groupName
          ? t('fleetTeams.jobs.oldOwnerPooled', { group: groupName })
          : t('fleetTeams.jobs.oldOwnerPooledWithoutGroup'),
      )
    }
    else {
      const reason = stringValue(oldOwnerPool.message)
        || stringValue(oldOwnerPool.code)
        || t('fleetTeams.jobs.unknownError')
      const warning = job.status === 'failed'
        ? ''
        : stringValue(result.warning)
      if (!warning || !warning.includes(reason))
        parts.push(t('fleetTeams.jobs.oldOwnerPoolFailed', { reason }))
    }
  }
  return parts.join(' · ')
}

interface ReleaseOutcomeCounts {
  returned: number
  disabled: number
  deleted: number
  absent: number
  failed: number
  banUnconfirmed: number
  total: number
}

interface GatewayRetryCounts {
  attempted: number
  released: number
  failed: number
  remaining: number
}

interface GatewayBackfillCounts {
  adopted: number
  relogin: number
}

function releaseOutcomeCounts(result: Record<string, unknown>, kind: string): ReleaseOutcomeCounts {
  const counts: ReleaseOutcomeCounts = {
    returned: 0,
    disabled: 0,
    deleted: 0,
    absent: 0,
    failed: 0,
    banUnconfirmed: 0,
    total: 0,
  }
  const addRelease = (value: unknown) => {
    const record = asObject(value)
    if (!record)
      return
    if (record.banUnconfirmed === true)
      counts.banUnconfirmed += 1
    const action = stringValue(record.action)
    if (action === 'returned')
      counts.returned += 1
    else if (action === 'disabled')
      counts.disabled += 1
    else if (action === 'deleted')
      counts.deleted += 1
    else if (action === 'absent')
      counts.absent += 1
    else if (record.ok === false || stringValue(record.code) || stringValue(record.message))
      counts.failed += 1
    else
      return
    counts.total += 1
  }
  const addGateway = (gateway: unknown, gatewayError: unknown) => {
    const record = asObject(gateway)
    if (record) {
      addRelease(record)
      return
    }
    if (stringValue(gatewayError)) {
      counts.failed += 1
      counts.total += 1
    }
  }
  const addReleasedList = (value: unknown) => {
    for (const item of arrayValue(value)) {
      const record = asObject(item)
      if (!record)
        continue
      addRelease(asObject(record.result) || record)
    }
  }
  if (kind === 'kick') {
    addGateway(result.gateway, result.gatewayError)
    return counts
  }
  if (kind === 'batch-remove-members') {
    for (const item of arrayValue(result.removed)) {
      const record = asObject(item)
      if (record)
        addGateway(record.gateway, record.gatewayError)
    }
    return counts
  }
  if (kind === 'batch-kick') {
    for (const item of arrayValue(result.kicked)) {
      const record = asObject(item)
      if (record)
        addGateway(record.gateway, record.gatewayError)
    }
    return counts
  }
  if (kind === 'clear-members') {
    for (const team of arrayValue(result.teams)) {
      const record = asObject(team)
      for (const item of arrayValue(record?.removed)) {
        const removed = asObject(item)
        if (removed)
          addGateway(removed.gateway, removed.gatewayError)
      }
    }
    return counts
  }
  if (kind === 'refill' || kind === 'fill') {
    addReleasedList(asObject(result.gateway)?.released)
    return counts
  }
  if (kind === 'refill-all' || kind === 'fill-all' || kind === 'maintenance') {
    for (const team of arrayValue(result.teams)) {
      const record = asObject(team)
      if (!record)
        continue
      addReleasedList(asObject(record.gateway)?.released)
      addReleasedList(asObject(asObject(record.refilled)?.gateway)?.released)
    }
    return counts
  }
  addReleasedList(asObject(result.gateway)?.released)
  return counts
}

function gatewayRetryCounts(result: Record<string, unknown>, kind: string): GatewayRetryCounts {
  const counts: GatewayRetryCounts = {
    attempted: 0,
    released: 0,
    failed: 0,
    remaining: 0,
  }
  const add = (value: unknown) => {
    const record = asObject(value)
    if (!record)
      return
    const released = Math.max(0, numberValue(record.released) ?? 0)
    const failed = Math.max(
      0,
      Array.isArray(record.failed)
        ? record.failed.length
        : (numberValue(record.failed) ?? 0),
    )
    const attempted = Math.max(0, numberValue(record.attempted) ?? released + failed)
    const remaining = Math.max(0, numberValue(record.remaining) ?? 0)
    counts.attempted += attempted
    counts.released += released
    counts.failed += failed
    counts.remaining += remaining
  }
  const addGateway = (value: unknown) => add(asObject(value)?.retried)
  if (kind === 'gateway-sync') {
    for (const team of arrayValue(result.teams)) {
      const record = asObject(team)
      add(record?.pendingRelease)
    }
    return counts
  }
  if (kind === 'refill' || kind === 'fill') {
    addGateway(result.gateway)
    return counts
  }
  if (kind === 'refill-all' || kind === 'fill-all' || kind === 'maintenance') {
    for (const team of arrayValue(result.teams)) {
      const record = asObject(team)
      if (!record)
        continue
      addGateway(record.gateway)
      addGateway(asObject(record.refilled)?.gateway)
    }
    return counts
  }
  addGateway(result.gateway)
  return counts
}

function gatewayBackfillCounts(result: Record<string, unknown>, kind: string): GatewayBackfillCounts {
  let adopted = 0
  let relogin = 0
  const visit = (gatewayValue: unknown) => {
    const gateway = asObject(gatewayValue)
    for (const item of arrayValue(gateway?.adopted)) {
      const record = asObject(item)
      if (record?.ok === true && stringValue(record.action) !== 'already')
        adopted += 1
    }
    for (const item of arrayValue(gateway?.relogin)) {
      const record = asObject(item)
      if (record?.ok === true)
        relogin += 1
    }
  }
  if (kind === 'refill' || kind === 'fill') {
    visit(result.gateway)
  }
  else if (kind === 'refill-all' || kind === 'fill-all' || kind === 'maintenance') {
    for (const team of arrayValue(result.teams)) {
      const record = asObject(team)
      if (!record)
        continue
      visit(record.gateway)
      visit(asObject(record.refilled)?.gateway)
    }
  }
  return { adopted, relogin }
}

function collectSeatSources(result: Record<string, unknown>) {
  const sources = new Set<string>()
  let snapshotAt = ''
  const add = (record: Record<string, unknown> | null) => {
    if (!record)
      return
    const source = stringValue(record.seatSource)
    if (source)
      sources.add(source)
    const snapshot = stringValue(record.seatSnapshotAt)
    if (snapshot && !snapshotAt)
      snapshotAt = snapshot
  }
  add(result)
  add(asObject(result.subscriptionResult))
  for (const team of arrayValue(result.teams)) {
    const record = asObject(team)
    if (!record)
      continue
    add(record)
    add(asObject(record.checked))
    add(asObject(record.refilled))
  }
  return {
    admin: sources.has('admin'),
    cached: sources.has('cached'),
    snapshotAt,
  }
}

function asObject(value: unknown) {
  return value !== null && typeof value === 'object' && !Array.isArray(value)
    ? value as Record<string, unknown>
    : null
}

function arrayValue(value: unknown) {
  return Array.isArray(value)
    ? value
    : []
}

function numberValue(value: unknown) {
  const numeric = Number(value)
  return Number.isFinite(numeric)
    ? numeric
    : null
}

function stringValue(value: unknown) {
  return typeof value === 'string'
    ? value.trim()
    : ''
}

function skippedTeamCount(result: Record<string, unknown>, kind: string) {
  if (kind !== 'refill-all' && kind !== 'fill-all' && kind !== 'maintenance')
    return 0
  if (!Array.isArray(result.skipped))
    return 0
  return result.skipped.filter((item) => {
    const entry = asObject(item)
    return Boolean(entry && stringValue(entry.motherId))
  }).length
}
