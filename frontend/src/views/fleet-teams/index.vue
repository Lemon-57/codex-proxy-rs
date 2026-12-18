<script setup lang="ts">
import type {
  FleetTeamCancelInvitePayload,
  FleetTeamMother,
  FleetTeamMotherCreatePayload,
  FleetTeamMotherUpdatePayload,
  FleetTeamTeam,
} from '@/api'

import {
  ZButton,
  ZCard,
  ZCheckbox,
  ZConfirmDialog,
  ZEmpty,
  ZPageHeader,
  ZPagination,
  ZTable,
  ZTag,
} from '@codex-proxy/ui'
import { ClipboardList, RefreshCw, Trash2, Users } from '@lucide/vue'
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import RecoverCredentialsDialog from './components/RecoverCredentialsDialog.vue'
import TaskPanelDialog from './components/TaskPanelDialog.vue'
import TeamDetailDialog from './components/TeamDetailDialog.vue'
import TeamDiscoverDialog from './components/TeamDiscoverDialog.vue'
import TeamEditorDialog from './components/TeamEditorDialog.vue'
import TeamOwnerCell from './components/TeamOwnerCell.vue'
import TeamRefillProgressCell from './components/TeamRefillProgressCell.vue'
import TeamRowActions from './components/TeamRowActions.vue'
import TeamSeatCell from './components/TeamSeatCell.vue'
import TeamStatusTags from './components/TeamStatusTags.vue'
import TeamToolbar from './components/TeamToolbar.vue'
import TransferTeamModal from './components/TransferTeamModal.vue'
import { useFleetTeams } from './composables/useFleetTeams'
import {
  fleetTeamColumns,
  fleetTeamPageSizes,
  fleetTeamStatusFilterOptions,
} from './constants'
import { formatFleetTeamDateTime } from './utils/format'
import {
  fleetTeamDailyRotation,
  fleetTeamDisplayName,
  fleetTeamWorkspaceId,
  refillFailureMessages,
} from './utils/teams'

const { t, locale } = useI18n({ useScope: 'global' })

const {
  now,
  mothers,
  children,
  loading,
  loadError,
  search,
  statusFilter,
  pageTeams,
  teamManagementIssue,
  pagination,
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
  filteredTeams,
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
} = useFleetTeams()

const emptyTitle = computed(() => {
  if (loadError.value)
    return t('fleetTeams.empty.loadFailed')
  if (search.value.trim() || statusFilter.value !== 'all')
    return t('fleetTeams.empty.noMatches')
  return t('fleetTeams.empty.noTeams')
})

const emptyDescription = computed(() => {
  if (loadError.value)
    return loadError.value
  if (search.value.trim() || statusFilter.value !== 'all')
    return t('fleetTeams.empty.noMatchesDescription')
  return t('fleetTeams.empty.noTeamsDescription')
})

const detailOpen = computed({
  get: () => showDetail.value,
  set: (value: boolean) => {
    if (value)
      showDetail.value = true
    else
      closeDetail()
  },
})
function motherFor(team: FleetTeamTeam): FleetTeamMother | null {
  return mothers.value.find(mother => mother.id === team.id) || null
}

function teamName(team: FleetTeamTeam) {
  return fleetTeamDisplayName(team, motherFor(team)) || t('fleetTeams.empty.unnamedTeam')
}

function teamWorkspace(team: FleetTeamTeam) {
  return fleetTeamWorkspaceId(team, motherFor(team))
}

function teamDaily(team: FleetTeamTeam) {
  return fleetTeamDailyRotation(motherFor(team), team)
}

function teamLastCheck(team: FleetTeamTeam) {
  const mother = motherFor(team)
  return formatFleetTeamDateTime(mother?.lastCheck || team.lastCheck, locale.value)
}

const failureMessages = computed(() => refillFailureMessages(jobs.value, t('fleetTeams.progress.removalUnconfirmed')))

function refillReason(team: FleetTeamTeam) {
  const progress = team.rotationProgress || motherFor(team)?.rotationProgress
  if (progress?.status !== 'partial' || !progress.startedAt || !progress.endedAt)
    return ''
  return failureMessages.value.get([progress.startedAt, progress.endedAt].join('/')) || ''
}

function handleTableClick(event: MouseEvent) {
  const target = event.target
  if (!(target instanceof Element))
    return
  if (target.closest('button, a, input, select, textarea, label, [role="checkbox"], [role="menu"]'))
    return
  const row = target.closest('tbody tr')
  if (!row?.parentElement)
    return
  const index = Array.from(row.parentElement.children).indexOf(row)
  const team = pageTeams.value[index]
  if (team)
    openDetail(team)
}

function handleSaveMother(payload: FleetTeamMotherCreatePayload | FleetTeamMotherUpdatePayload) {
  void saveMother(payload)
}

function handleDetailSync() {
  if (selectedTeam.value)
    void syncTeam(selectedTeam.value.id)
}

function handleDetailCheck() {
  if (selectedTeam.value)
    void checkTeam(selectedTeam.value.id)
}

function handleDetailPromote(ids: string[]) {
  if (selectedTeam.value)
    void promoteMembers(selectedTeam.value.id, ids)
}

function handleDetailNormalize() {
  if (selectedTeam.value)
    void normalizeOwners(selectedTeam.value.id)
}

function handleDetailRemoveOne(target: Parameters<typeof removeTeamMember>[1]) {
  if (selectedTeam.value)
    void removeTeamMember(selectedTeam.value.id, target)
}

function handleDetailRemoveMany(targets: Parameters<typeof batchRemoveMembers>[1]) {
  if (selectedTeam.value)
    void batchRemoveMembers(selectedTeam.value.id, targets)
}

function handleDetailCancelInvite(childId: string, payload: FleetTeamCancelInvitePayload) {
  void cancelInvite(childId, payload)
}

function handleDetailClear() {
  if (selectedTeam.value)
    void clearTeamMembers(selectedTeam.value.id)
}

function handleTransfer(motherId: string, childId: string) {
  void submitTransfer(motherId, childId)
}

function handleRecover(payload: Parameters<typeof recoverTeam>[0]) {
  void recoverTeam(payload)
}
</script>

<template>
  <div class="flex h-page min-h-min! w-full flex-none! flex-col">
    <ZPageHeader
      :title="t('fleetTeams.title')"
      :description="t('fleetTeams.description')"
    >
      <template #actions>
        <ZButton variant="plain" @click="openTaskPanel">
          <template #icon>
            <ClipboardList class="size-4" :class="{ 'text-z-primary-text': activeJobCount > 0 }" />
          </template>
          {{ t('fleetTeams.toolbar.taskCenter') }}
          <span
            v-if="activeJobCount > 0"
            class="inline-flex min-w-5 items-center justify-center rounded-full bg-z-primary-container px-1.5 text-[11px] leading-5 font-heavy text-z-primary-on-container tabular-nums"
          >
            {{ activeJobCount }}
          </span>
        </ZButton>
        <ZButton variant="plain" :loading="loading" @click="refreshCurrent">
          <template #icon>
            <RefreshCw class="size-4" :class="{ 'animate-spin motion-reduce:animate-none': loading }" />
          </template>
          {{ t('common.actions.refresh') }}
        </ZButton>
      </template>
    </ZPageHeader>

    <ZCard class="mt-5 flex min-h-125 flex-1 basis-0 flex-col">
      <template #header>
        <TeamToolbar
          v-model:search="search"
          v-model:status="statusFilter"
          :status-options="fleetTeamStatusFilterOptions"
          :busy="actionBusy"
          @check-all="checkAllTeams"
          @sync-gateway="syncGateway"
          @refill-all="showRefillAll = true"
          @fill-all="fillAllTeams"
          @transfer="showTransfer = true"
          @discover="openDiscoverTeam"
          @manual="openCreateTeam"
        />
      </template>

      <template #body>
        <div class="flex h-full min-h-0 flex-col">
          <div class="mb-3 flex flex-wrap items-center gap-3">
            <ZButton variant="plain" :disabled="actionBusy || loading || !filteredTeams.length" @click="toggleFiltered">
              {{ allChecked ? t('fleetTeams.detail.clearSelection') : t('fleetTeams.detail.selectFiltered', { count: filteredTeams.length }) }}
            </ZButton>
            <span class="text-z-xs text-z-text-secondary">{{ t('fleetTeams.detail.checkedTeams', { count: checkedTeams.length }) }}</span>
            <ZButton type="danger" variant="plain" :disabled="!checkedTeams.length || actionBusy || loading" @click="requestDeleteTeam()">
              <template #icon>
                <Trash2 class="size-4" />
              </template>
              {{ t('fleetTeams.detail.deleteSelected') }}
            </ZButton>
          </div>
          <div class="min-h-0 flex-1">
            <ZTable
              class="min-h-0"
              :columns="fleetTeamColumns"
              :data="pageTeams"
              :loading="loading"
              :empty-text="emptyTitle"
              row-class-name="cursor-pointer"
              @click="handleTableClick"
            >
              <template #header-selection>
                <ZCheckbox
                  :model-value="allChecked"
                  :indeterminate="checkedTeams.length > 0 && !allChecked"
                  :disabled="actionBusy || loading || !filteredTeams.length"
                  :aria-label="t('fleetTeams.detail.selectFiltered', { count: filteredTeams.length })"
                  @update:model-value="toggleFiltered"
                />
              </template>
              <template #selection="{ row }">
                <ZCheckbox
                  :model-value="checkedIds.has(row.id)"
                  :disabled="actionBusy || loading"
                  :aria-label="t('fleetTeams.detail.selectTeam', { name: teamName(row) })"
                  @update:model-value="toggleTeam(row.id)"
                />
              </template>
              <template #identity="{ row }">
                <div class="flex min-w-0 items-center gap-3">
                  <span class="grid size-8 shrink-0 place-items-center rounded-z bg-z-primary-container text-z-primary-on-container">
                    <Users class="size-4" aria-hidden="true" />
                  </span>
                  <div class="grid min-w-0 gap-0.5">
                    <button
                      type="button"
                      class="w-fit max-w-full truncate border-0 bg-transparent p-0 text-left text-z-sm font-heavy text-z-text outline-none hover:text-z-primary-text focus-visible:text-z-primary-text"
                      @click.stop="openDetail(row)"
                    >
                      {{ teamName(row) }}
                    </button>
                    <span class="truncate font-mono text-z-xs text-z-text-quaternary">
                      {{ teamWorkspace(row) || t('fleetTeams.status.noWorkspace') }}
                    </span>
                  </div>
                </div>
              </template>
              <template #owner="{ row }">
                <TeamOwnerCell :team="row" :mother="motherFor(row)" />
              </template>
              <template #status="{ row }">
                <TeamStatusTags :team="row" :now="now" :mother="motherFor(row)" :management-invalid="!!teamManagementIssue(row)" />
              </template>
              <template #seats="{ row }">
                <TeamSeatCell :team="row" />
              </template>
              <template #rotationMode="{ row }">
                <div class="flex flex-wrap items-center gap-1.5">
                  <ZTag :type="row.rotationMode === 'rotating' ? 'primary' : 'default'">
                    {{ row.rotationMode === 'rotating'
                      ? t('fleetTeams.rotation.rotating')
                      : t('fleetTeams.rotation.fixed') }}
                  </ZTag>
                  <span class="text-z-xs text-z-text-tertiary">
                    {{ row.rotationEnabled === false
                      ? t('fleetTeams.rotation.autoOff')
                      : t('fleetTeams.rotation.autoOn') }}
                  </span>
                </div>
              </template>
              <template #dailyRotation="{ row }">
                <span
                  class="font-mono text-z-sm font-emphasis tabular-nums"
                  :class="teamDaily(row).remaining === 0 ? 'text-z-warning' : 'text-z-text'"
                >
                  {{ teamDaily(row).count }} / {{ teamDaily(row).limit }}
                </span>
              </template>
              <template #lastCheck="{ row }">
                <span v-if="teamLastCheck(row)" class="text-z-xs text-z-text-secondary">
                  <time :datetime="motherFor(row)?.lastCheck || row.lastCheck || undefined">{{ teamLastCheck(row) }}</time>
                </span>
                <span v-else class="text-z-text-quaternary">{{ t('fleetTeams.time.notChecked') }}</span>
              </template>
              <template #refillProgress="{ row }">
                <ZTag v-if="teamManagementIssue(row) === 'skipped'" type="warning">
                  {{ t('fleetTeams.jobs.skipped') }}
                </ZTag>
                <span v-else-if="teamManagementIssue(row)">—</span>
                <TeamRefillProgressCell v-else :reason="refillReason(row)" :progress="row.rotationProgress || motherFor(row)?.rotationProgress" />
              </template>
              <template #actions="{ row }">
                <TeamRowActions
                  :team="row"
                  :busy="actionBusy"
                  @detail="openDetail(row)"
                  @edit="openEditTeam(row)"
                  @sync="syncTeam(row.id)"
                  @check="checkTeam(row.id)"
                  @refill="requestRefillTeam(row)"
                  @fill="fillTeam(row.id)"
                  @recover="openRecoverTeam(row.id)"
                  @delete="requestDeleteTeam(row)"
                />
              </template>
              <template #empty>
                <ZEmpty :title="emptyTitle" :description="emptyDescription">
                  <template v-if="loadError" #action>
                    <ZButton type="primary" :loading="loading" @click="refreshCurrent">
                      {{ t('fleetTeams.empty.retry') }}
                    </ZButton>
                  </template>
                </ZEmpty>
              </template>
            </ZTable>
          </div>
          <ZPagination
            v-bind="pagination"
            :page-sizes="fleetTeamPageSizes"
            :disabled="loading"
            @current-change="handlePageChange"
            @size-change="handlePageSizeChange"
          />
        </div>
      </template>
    </ZCard>

    <TeamDetailDialog
      v-if="selectedTeam"
      v-model="detailOpen"
      :team="selectedTeam"
      :refill-reason="refillReason(selectedTeam)"
      :now="now"
      :management-invalid="!!teamManagementIssue(selectedTeam)"
      :mother="selectedMother"
      :children="children"
      :loading="detailLoading"
      :busy="actionBusy || detailLoading"
      @sync="handleDetailSync"
      @check="handleDetailCheck"
      @promote="handleDetailPromote"
      @normalize="handleDetailNormalize"
      @remove-one="handleDetailRemoveOne"
      @remove-many="handleDetailRemoveMany"
      @cancel-invite="handleDetailCancelInvite"
      @clear="handleDetailClear"
    />

    <TeamEditorDialog
      v-model="showEditor"
      :mode="editingMotherId ? 'edit' : 'create'"
      :mother="editingMother"
      :saving="saving"
      @save="handleSaveMother"
    />

    <TeamDiscoverDialog
      v-model="showDiscover"
      :submit="runDiscover"
      :job="discoverJob"
      @saved="loadState(true)"
    />

    <RecoverCredentialsDialog
      v-model="showRecover"
      :mother="recoverMother"
      :saving="actionBusy"
      @submit="handleRecover"
    />

    <TransferTeamModal
      v-if="showTransfer"
      v-model="showTransfer"
      :submitting="actionBusy"
      @submit="handleTransfer"
    />

    <TaskPanelDialog
      v-model="showTaskPanel"
      :jobs="jobs"
      :loading="jobsLoading"
      :active-count="activeJobCount"
      :cancelling-ids="cancellingJobIds"
      @refresh="loadJobs(false)"
      @cancel="cancelJob"
    />

    <ZConfirmDialog
      v-model="showRefillAll"
      :title="t('fleetTeams.confirm.refillAllTitle')"
      :description="t('fleetTeams.confirm.refillAllDescription')"
      destructive
      :confirm-text="t('fleetTeams.confirm.refillAllAction')"
      :loading="isSubmitting('maintenance-refill-all')"
      @confirm="confirmRefillAll"
    >
      <p class="m-0">
        {{ t('fleetTeams.confirm.refillAllBody') }}
      </p>
      <p class="mt-3 mb-0 text-z-sm text-z-text-secondary">
        {{ t('fleetTeams.confirm.fillFromPool') }}
      </p>
      <p class="mt-3 mb-0 text-z-sm text-z-text-tertiary">
        {{ t('fleetTeams.confirm.refillAllDetail') }}
      </p>
    </ZConfirmDialog>

    <ZConfirmDialog
      v-model="showRefillTeam"
      :title="t('fleetTeams.confirm.refillTeamTitle')"
      :description="t('fleetTeams.confirm.refillTeamDescription')"
      destructive
      :confirm-text="t('fleetTeams.confirm.refillTeamAction')"
      :loading="Boolean(pendingRefillTeam && isSubmitting(`refill:${pendingRefillTeam.id}`))"
      @confirm="confirmRefillTeam"
    >
      <p class="m-0">
        {{ t('fleetTeams.confirm.refillTeamBody', {
          name: pendingRefillTeam ? teamName(pendingRefillTeam) : '—',
        }) }}
      </p>
      <p class="mt-3 mb-0 text-z-sm text-z-text-secondary">
        {{ t('fleetTeams.confirm.fillFromPool') }}
      </p>
      <p class="mt-3 mb-0 text-z-sm text-z-text-tertiary">
        {{ t('fleetTeams.confirm.refillAllDetail') }}
      </p>
    </ZConfirmDialog>

    <ZConfirmDialog
      v-model="showDeleteTeam"
      :title="t('fleetTeams.confirm.deleteTitle')"
      :description="t('fleetTeams.confirm.deleteDescription')"
      destructive
      :confirm-text="t('common.actions.delete')"
      :loading="deleting"
      @confirm="confirmDeleteTeam"
    >
      <p class="m-0">
        {{ t('fleetTeams.confirm.deleteMany', { count: pendingDeleteTeams.length }) }}
      </p>
      <ul class="my-2 max-h-48 overflow-y-auto pl-5 text-z-sm">
        <li v-for="team in pendingDeleteTeams" :key="team.id">
          {{ teamName(team) }}
        </li>
      </ul>
      <p class="mt-3 mb-0 text-z-sm text-z-text-tertiary">
        {{ t('fleetTeams.confirm.deleteDetail') }}
      </p>
    </ZConfirmDialog>
  </div>
</template>
