# 检索效果评测

固定语料 + 标注查询集的最小评测，用来给检索改动（融合权重、分词、切块）
建立可比基线。

```sh
cargo build
SIDEMEM_CONFIG=./config.toml python3 eval/run.py
```

`run.py` 会：

1. 校验 `queries.json` 里每个 `quote` 确实存在于对应源文件；
2. 用 `sidemem add` 把 `corpus` 里的文件索引进临时数据库（默认 `/tmp/sidemem-eval/eval.db`）；
3. 按多组 `向量权重,FTS权重` 跑 `search --json`，输出 Recall@1/3/5/10 与 MRR@10。

## 标注格式

每条查询给 1~3 个 `{path, quote}`。命中结果只要路径匹配、且 chunk 内容包含
`quote` 就算相关。用引用句而不是 chunk id，重建索引后标注仍然有效。

```json
{
  "id": "prune-no-api",
  "query": "prune 命令为什么不调用 API",
  "relevant": [{ "path": "docs/USAGE.md", "quote": "不调用任何 API，纯本地操作" }]
}
```

修改语料或新增查询后不需要改脚本。评测会调用 Embedding API，因此不要放进 CI；
CI 只跑确定性的单元测试。
