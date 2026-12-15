<script setup lang="ts">
import type { FleetSettingsHistoryItem } from '@/api'
import {
  defineTableColumns,
  ZButton,
  ZCard,
  ZPagination,
  ZTable,
  ZTag,
} from '@codex-proxy/ui'
import { RefreshCw } from '@lucide/vue'
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import { formatSettingsTime } from '../utils/format'

defineProps<{
  items: FleetSettingsHistoryItem[]
  loading: boolean
  error: string
  total: number
}>()

const emit = defineEmits<{
  refresh: []
  pageChange: [page: number]
  pageSizeChange: [pageSize: number]
}>()

const { t } = useI18n({ useScope: 'global' })
const page = defineModel<number>('page', { required: true })
const pageSize = defineModel<number>('pageSize', { required: true })

const columns = computed(() => defineTableColumns<FleetSettingsHistoryItem>([
  {
    key: 'time',
    label: t('fleetSettings.history.time'),
    kind: 'datetime',
    size: 'md',
    formatter: value => formatSettingsTime(typeof value === 'string'
      ? value
      : null),
  },
  {
    key: 'action',
    label: t('fleetSettings.history.action'),
    kind: 'identity',
    size: 'md',
  },
  {
    key: 'detail',
    label: t('fleetSettings.history.detail'),
    kind: 'custom',
    size: '2xl',
  },
  {
    key: 'result',
    label: t('fleetSettings.history.result'),
    kind: 'status',
    size: 'sm',
  },
]))

function resultLabel(result: string) {
  if (result === 'success')
    return t('fleetSettings.history.resultSuccess')
  if (result === 'partial')
    return t('fleetSettings.history.resultPartial')
  if (result === 'error' || result === 'failed')
    return t('fleetSettings.history.resultFailed')
  return result || t('fleetSettings.history.resultUnknown')
}

function resultTone(result: string) {
  if (result === 'success')
    return 'success' as const
  if (result === 'partial')
    return 'warning' as const
  if (result === 'error' || result === 'failed')
    return 'danger' as const
  return 'default' as const
}

function handlePageChange(value: number) {
  if (value === page.value)
    return
  page.value = value
  emit('pageChange', value)
}

function handlePageSizeChange(value: number) {
  if (value === pageSize.value)
    return
  pageSize.value = value
  if (page.value !== 1)
    page.value = 1
  emit('pageSizeChange', value)
}
</script>

<template>
  <ZCard
    :title="t('fleetSettings.history.title')"
    :description="t('fleetSettings.history.description')"
    class="flex min-h-125 flex-1 flex-col"
  >
    <template #actions>
      <ZButton variant="plain" :loading="loading" @click="emit('refresh')">
        <template #icon>
          <RefreshCw
            class="size-4"
            :class="{ 'animate-spin motion-reduce:animate-none': loading }"
          />
        </template>
        {{ t('common.actions.refresh') }}
      </ZButton>
    </template>

    <div class="flex h-full min-h-0 flex-col">
      <p
        v-if="error"
        class="mb-3 mt-0 rounded-z bg-z-error-container px-3 py-2 text-z-sm text-z-error-on-container"
        role="alert"
      >
        {{ error }}
      </p>

      <ZTable
        class="min-h-0 flex-1"
        :columns="columns"
        :data="items"
        row-key="id"
        :loading="loading"
        :empty-text="t('fleetSettings.history.empty')"
      >
        <template #action="{ row }">
          <span class="font-emphasis text-z-text">{{ row.action }}</span>
        </template>
        <template #detail="{ row }">
          <span class="block break-words text-z-text-secondary">{{ row.detail }}</span>
        </template>
        <template #result="{ row }">
          <ZTag :type="resultTone(row.result)" size="small">
            {{ resultLabel(row.result) }}
          </ZTag>
        </template>
      </ZTable>

      <ZPagination
        :current-page="page"
        :page-size="pageSize"
        :page-sizes="[20, 50, 100]"
        :total="total"
        :disabled="loading"
        @current-change="handlePageChange"
        @size-change="handlePageSizeChange"
      />
    </div>
  </ZCard>
</template>
