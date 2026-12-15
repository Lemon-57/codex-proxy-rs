/**
 * 把账号资料按长度至少 4 的连续连字符切分，并按字典序返回全部字段候选。
 * 每段只消费 4 个连字符；左侧是邮箱时优先把多出的连字符放到右侧字段开头，否则放到左侧字段末尾。
 */
export function credentialFieldCandidates(value: string): string[][] {
  const text = value.trim()
  const base: string[] = []
  const extras: Array<{ boundary: number, extra: string }> = []
  let start = 0
  let pos = 0
  while (pos < text.length) {
    if (text[pos] !== '-') {
      pos += 1
      continue
    }
    const runStart = pos
    while (text[pos] === '-')
      pos += 1
    if (pos - runStart >= 4) {
      base.push(text.slice(start, runStart))
      const boundary = base.length - 1
      if (pos - runStart > 4) {
        extras.push({
          boundary,
          extra: '-'.repeat(pos - runStart - 4),
        })
      }
      start = pos
    }
  }
  base.push(text.slice(start))

  let candidates: string[][] = [base]
  for (const { boundary, extra } of extras) {
    const preferredLeft = boundary !== 0
    const expanded: string[][] = []
    for (const fields of candidates) {
      for (const attachLeft of [preferredLeft, !preferredLeft]) {
        const next = fields.slice()
        if (attachLeft)
          next[boundary] = (next[boundary] ?? '') + extra
        else
          next[boundary + 1] = extra + (next[boundary + 1] ?? '')
        expanded.push(next)
      }
    }
    candidates = expanded
  }
  return candidates
}
