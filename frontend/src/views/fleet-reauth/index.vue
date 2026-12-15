<script setup lang="ts">
import { useTableColumns, ZButton, ZCard, ZCheckbox, ZConfirmDialog, ZPageHeader, ZPagination, ZTable, ZTableColumnSettings, ZTag } from '@codex-proxy/ui'
import { ListTodo, RefreshCw } from '@lucide/vue'
import { ref } from 'vue'
import { useI18n } from 'vue-i18n'
import AccountActions from './components/AccountActions.vue'
import AccountBulkActions from './components/AccountBulkActions.vue'
import AccountGroupsCell from './components/AccountGroupsCell.vue'
import AccountIdentityCell from './components/AccountIdentityCell.vue'
import AccountImportDialog from './components/AccountImportDialog.vue'
import AccountResultCell from './components/AccountResultCell.vue'
import EnableAccountsConfirm from './components/EnableAccountsConfirm.vue'
import ForceWorkspaceDialog from './components/ForceWorkspaceDialog.vue'
import ImportRecordsDialog from './components/ImportRecordsDialog.vue'
import ReauthFilters from './components/ReauthFilters.vue'
import ReauthMetrics from './components/ReauthMetrics.vue'
import ReauthSettingsBar from './components/ReauthSettingsBar.vue'
import TeamDirectoryDialog from './components/TeamDirectoryDialog.vue'
import { useReauthManager } from './composables/useReauthManager'
import { fleetReauthColumns, fleetReauthPageSizes } from './constants'
import { dateOnly, displayTime, isActive, planLabel, planTagType, statusText, statusTone } from './utils/format'

const { t } = useI18n({ useScope: 'global' })
const {
  accounts,
  active: activeQueue,
  activeImportCount,
  allIndeterminate,
  allSelected,
  accountEmptyText,
  accountSelection,
  accountStatusOptions,
  authPlaceholder,
  authSelection,
  authStatusOptions,
  authorizationView,
  automationBusy,
  automationEnabled,
  automationLoaded,
  batchProgressText,
  busy,
  cancel,
  canForce,
  canFreeFallback,
  chosen,
  clearSelection,
  closeImport,
  concurrencyBusy,
  concurrencyOptions,
  concurrencySelection,
  confirmDeleteSelected,
  confirmEnableSelected,
  confirmFreeFallback,
  counters,
  deleting,
  directoryActionsReady,
  directoryCompleting,
  directoryPartialWarning,
  enableChosen,
  enableTargets,
  enabling,
  executorError,
  executorLoaded,
  executorStatus,
  filtered,
  forceSource,
  forceTarget,
  freeFallbackTarget,
  importEntries,
  importError,
  importsActive,
  importText,
  jobOf,
  lastUpdated,
  load,
  loading,
  openForce,
  openImport,
  page,
  pageIndeterminate,
  pageSelected,
  pageSize,
  plan,
  planOptions,
  ready,
  reauthChosen,
  redetectForce,
  refreshWarning,
  requestDeleteSelected,
  requestEnableSelected,
  requestFreeFallback,
  requestStopQueue,
  resultOf,
  search,
  selectAll,
  selectedIds,
  selectedRowKeys,
  selectOne,
  selectPage,
  setAutomation,
  setConcurrency,
  showDeleteConfirm,
  showEnableConfirm,
  showForce,
  showFreeFallback,
  showImport,
  showImportRecords,
  showResults,
  showStopConfirm,
  submit,
  submitForce,
  submitImport,
  supplier,
  supplierOptions,
  visible,
} = useReauthManager()

const {
  visibleColumns,
  columnOptions,
  setColumnVisible,
  setColumnOrder,
  resetColumns,
} = useTableColumns(fleetReauthColumns, 'fleet-reauth-accounts')
const showTeamDirectory = ref(false)

function handleConcurrencyChange(value: string) {
  const parsed = Number(value)
  if (Number.isInteger(parsed))
    void setConcurrency(parsed)
}
</script>

<template>
  <div class="@container flex h-page min-h-min! w-full flex-none! flex-col">
    <ZPageHeader
      :title="t('fleetReauth.title')"
      :description="t('fleetReauth.description')"
    >
      <template #actions>
        <div class="flex w-[100cqw] max-w-[100cqw] flex-wrap items-center justify-end gap-x-4 gap-y-2 @3xl:w-auto">
          <ReauthSettingsBar
            :automation-enabled="automationEnabled"
            :automation-loaded="automationLoaded"
            :automation-busy="automationBusy"
            :concurrency-busy="concurrencyBusy"
            :concurrency-options="concurrencyOptions"
            :concurrency-selection="concurrencySelection"
            :executor-error="executorError"
            :executor-loaded="executorLoaded"
            :executor-status="executorStatus"
            @automation-change="setAutomation"
            @concurrency-change="handleConcurrencyChange"
          />
          <div class="flex items-center gap-2">
            <ZButton
              variant="text"
              @click="showTeamDirectory = true"
            >
              {{ t('fleetReauth.teamDirectory.button') }}
            </ZButton>
            <ZButton
              variant="plain"
              :disabled="loading || directoryCompleting || busy"
              @click="load"
            >
              <template #icon>
                <RefreshCw
                  class="size-4"
                  :class="{ 'animate-spin motion-reduce:animate-none': loading || directoryCompleting }"
                />
              </template>
              {{ t('fleetReauth.actions.refresh') }}
            </ZButton>
          </div>
        </div>
      </template>
    </ZPageHeader>

    <ZCard class="mt-4 flex min-h-min flex-1 basis-0 flex-col">
      <template #header>
        <ReauthFilters
          v-model:search="search"
          v-model:plan="plan"
          v-model:account-filter="accountSelection"
          v-model:auth-selection="authSelection"
          v-model:supplier="supplier"
          :account-status-options="accountStatusOptions"
          :auth-placeholder="authPlaceholder"
          :auth-status-options="authStatusOptions"
          :busy="busy"
          :plan-options="planOptions"
          :supplier-options="supplierOptions"
          @import="openImport"
        >
          <template #actions>
            <ZButton
              v-if="importEntries.length"
              class="whitespace-nowrap"
              @click="showImportRecords = true"
            >
              <template #icon>
                <ListTodo class="size-4" />
              </template>
              {{ t('fleetReauth.imports.title') }}
              <span v-if="activeImportCount" class="font-mono text-z-link">{{ activeImportCount }}</span>
            </ZButton>
            <ZTableColumnSettings
              :options="columnOptions"
              @change="setColumnVisible"
              @reorder="setColumnOrder"
              @reset="resetColumns"
            />
          </template>
        </ReauthFilters>

        <div class="mt-3 flex w-full flex-wrap items-center justify-between gap-x-4 gap-y-2">
          <ReauthMetrics :metrics="counters" @select="showResults" />
          <AccountBulkActions
            :active-queue="activeQueue"
            :all-indeterminate="allIndeterminate"
            :all-selected="allSelected"
            :busy="busy"
            :deleting="deleting"
            :directory-actions-ready="directoryActionsReady"
            :enable-count="enableChosen.length"
            :enabling="enabling"
            :filtered-count="filtered.length"
            :reauth-count="reauthChosen.length"
            :selected-count="chosen.length"
            @clear="clearSelection"
            @delete="requestDeleteSelected"
            @enable="requestEnableSelected"
            @reauth="submit(reauthChosen)"
            @stop-queue="requestStopQueue"
            @toggle-all="selectAll"
          />
        </div>
      </template>

      <template #body>
        <div class="flex h-full min-h-0 flex-col">
          <ZTable
            class="min-h-100! flex-1 basis-0"
            size="small"
            :columns="visibleColumns"
            :data="visible"
            row-key="id"
            :loading="loading && !accounts.length"
            :selected-row-keys="selectedRowKeys"
            :empty-text="accountEmptyText"
          >
            <template #header-selection>
              <ZCheckbox
                :model-value="pageSelected"
                :indeterminate="pageIndeterminate"
                :disabled="!visible.length || busy || !directoryActionsReady"
                :aria-label="t('fleetReauth.selection.selectCurrentPageAria')"
                :title="t('fleetReauth.selection.selectCurrentPageTitle')"
                @update:model-value="selectPage"
              />
            </template>

            <template #selection="{ row }">
              <ZCheckbox
                :model-value="selectedIds.has(row.id)"
                :disabled="busy || !directoryActionsReady"
                :aria-label="t('fleetReauth.selection.selectAccountAria', { account: row.email || row.name })"
                @update:model-value="selectOne(row.id, $event)"
              />
            </template>

            <template #identity="{ row }">
              <AccountIdentityCell :account="row" />
            </template>

            <template #plan="{ row }">
              <ZTag :type="planTagType(row.planType)" size="small">
                {{ planLabel(row.planType || 'unknown') }}
              </ZTag>
            </template>

            <template #groups="{ row }">
              <AccountGroupsCell :groups="row.groups" />
            </template>

            <template #status="{ row }">
              <ZTag :type="statusTone(row)" size="small">
                {{ statusText(row) }}
              </ZTag>
            </template>

            <template #supplier="{ row }">
              <span class="block truncate" :title="row.supplier || undefined">
                {{ row.supplier || '—' }}
              </span>
            </template>

            <template #manualExpiry="{ row }">
              <span class="block truncate" :title="row.manualExpiresAtDisplay || row.manualExpiresAt || undefined">
                {{ dateOnly(row.manualExpiresAtDisplay) || displayTime(row.manualExpiresAt) }}
              </span>
            </template>

            <template #lastUsed="{ row }">
              <span
                class="block truncate"
                :title="row.usage?.lastUsedAtFullDisplay || row.usage?.lastUsedAt || undefined"
              >
                {{
                  row.usage?.lastUsedAtDisplay
                    || (row.usage?.lastUsedAt ? displayTime(row.usage.lastUsedAt) : t('fleetReauth.table.neverUsed'))
                }}
              </span>
            </template>

            <template #result="{ row }">
              <AccountResultCell
                :view="authorizationView(row)"
                :active="isActive(resultOf(row))"
              />
            </template>

            <template #actions="{ row }">
              <AccountActions
                :account-name="row.email || row.name"
                :active-job="isActive(jobOf(row))"
                :busy="busy"
                :can-force="canForce(row)"
                :can-free-fallback="canFreeFallback(row)"
                :directory-actions-ready="directoryActionsReady"
                :ready="ready(row)"
                @cancel="cancel(jobOf(row))"
                @force="openForce(row)"
                @free-fallback="requestFreeFallback(row)"
                @reauthorize="submit([row])"
              />
            </template>
          </ZTable>

          <div class="flex min-w-0 shrink-0 flex-wrap items-center gap-x-4">
            <p class="m-0 mt-2 flex min-w-0 flex-wrap items-center gap-x-3 text-z-xs" role="status">
              <span v-if="batchProgressText" class="text-z-link">{{ batchProgressText }}</span>
              <span v-if="directoryPartialWarning" class="text-z-text-tertiary">{{ directoryPartialWarning }}</span>
              <span v-else-if="refreshWarning" class="text-z-text-tertiary">{{ refreshWarning }}</span>
              <span v-else-if="lastUpdated" class="text-z-text-tertiary">{{ t('fleetReauth.table.updatedAt', { time: displayTime(lastUpdated) }) }}</span>
              <span v-else class="text-z-text-tertiary">{{ t('fleetReauth.table.readingStatus') }}</span>
            </p>
            <ZPagination
              v-model:current-page="page"
              v-model:page-size="pageSize"
              class="min-w-0 flex-1"
              :total="filtered.length"
              :page-sizes="fleetReauthPageSizes"
              :disabled="loading"
            />
          </div>
        </div>
      </template>
    </ZCard>

    <AccountImportDialog
      v-model="showImport"
      v-model:text="importText"
      :active="activeQueue > 0"
      :busy="busy"
      :error="importError"
      @cancel="closeImport"
      @submit="submitImport"
    />

    <ImportRecordsDialog
      v-model="showImportRecords"
      :entries="importEntries"
      :active="importsActive"
      :busy="busy"
      @cancel="cancel"
    />

    <ForceWorkspaceDialog
      v-model="showForce"
      :busy="busy"
      :source="forceSource"
      :target="forceTarget"
      @redetect="redetectForce"
      @submit="submitForce"
    />

    <EnableAccountsConfirm
      v-model="showEnableConfirm"
      :loading="enabling"
      :selected-count="enableChosen.length"
      :target-count="enableTargets.length"
      @confirm="confirmEnableSelected"
    />

    <ZConfirmDialog
      v-model="showDeleteConfirm"
      :title="t('fleetReauth.deleteDialog.title')"
      destructive
      :confirm-text="t('fleetReauth.deleteDialog.confirm')"
      :loading="deleting"
      :confirm-disabled="chosen.length === 0"
      @confirm="confirmDeleteSelected"
    >
      <p class="m-0 text-z-sm text-z-text-secondary">
        {{ t('fleetReauth.deleteDialog.description', { count: chosen.length }) }}
      </p>
    </ZConfirmDialog>

    <ZConfirmDialog
      v-model="showStopConfirm"
      :title="t('fleetReauth.stopDialog.title')"
      destructive
      :confirm-text="t('fleetReauth.stopDialog.confirm')"
      :loading="busy"
      @confirm="cancel()"
    >
      <p class="m-0 text-z-sm text-z-text-secondary">
        {{ t('fleetReauth.stopDialog.description') }}
      </p>
    </ZConfirmDialog>

    <ZConfirmDialog
      v-model="showFreeFallback"
      :title="t('fleetReauth.freeFallbackDialog.title')"
      :confirm-text="t('fleetReauth.freeFallbackDialog.confirm')"
      :loading="busy"
      @confirm="confirmFreeFallback"
    >
      <p class="m-0 text-z-sm text-z-text-secondary">
        {{
          t('fleetReauth.freeFallbackDialog.description', {
            account: freeFallbackTarget?.email || freeFallbackTarget?.name || '',
          })
        }}
      </p>
      <p class="mt-2 mb-0 text-z-sm text-z-warning-text">
        {{ t('fleetReauth.freeFallbackDialog.warning') }}
      </p>
    </ZConfirmDialog>

    <TeamDirectoryDialog
      v-if="showTeamDirectory"
      @close="showTeamDirectory = false"
    />
  </div>
</template>
