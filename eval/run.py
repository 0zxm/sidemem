#!/usr/bin/env python3
"""sidemem 检索效果评测：固定语料 + 标注查询集，输出 Recall@k / MRR。

用法（在仓库根目录执行）：
    cargo build
    python3 eval/run.py

只依赖 Python 标准库。评测需要调用 Embedding API（索引语料 + 编码查询），
密钥沿用 sidemem 的配置读取顺序（--config / SIDEMEM_CONFIG / config.toml）。

标注格式见 eval/queries.json：每条查询给 1~3 个 (path, quote)，
quote 必须原样出现在对应源文件里；命中的 chunk 只要包含该 quote 且路径
匹配，就算相关。用 quote 而不是 chunk id，重建索引后标注仍然有效。
"""

import argparse
import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path

K_VALUES = [1, 3, 5, 10]


def parse_weights(raw):
    weights = []
    for item in raw.split(";"):
        item = item.strip()
        if not item:
            continue
        vector, fts = item.split(",")
        weights.append((float(vector), float(fts)))
    return weights


def validate_labels(repo, spec):
    missing = []
    for query in spec["queries"]:
        for relevant in query["relevant"]:
            path = repo / relevant["path"]
            text = path.read_text(encoding="utf-8")
            if relevant["quote"] not in text:
                missing.append((query["id"], relevant["path"], relevant["quote"]))
    if missing:
        for query_id, path, quote in missing:
            print(f"标注失效: {query_id} 的 quote 不在 {path}: {quote!r}", file=sys.stderr)
        raise SystemExit(1)


def run(cmd, env=None):
    result = subprocess.run(cmd, capture_output=True, text=True, env=env)
    if result.returncode != 0:
        raise SystemExit(
            f"命令失败: {' '.join(cmd)}\nstdout:\n{result.stdout}\nstderr:\n{result.stderr}"
        )
    return result.stdout


def index_corpus(repo, binary, config, db, corpus):
    for relative in corpus:
        run([binary, "add", str(repo / relative), "--db", db, "--config", config])


def search(binary, config, db, query, limit, vector_weight, fts_weight):
    env = os.environ.copy()
    env["SIDEMEM_HYBRID_VEC_WEIGHT"] = str(vector_weight)
    env["SIDEMEM_HYBRID_FTS_WEIGHT"] = str(fts_weight)
    output = run(
        [
            binary,
            "search",
            query,
            "-k",
            str(limit),
            "--json",
            "--db",
            db,
            "--config",
            config,
        ],
        env=env,
    )
    return json.loads(output)


def first_relevant_rank(hits, relevant):
    for rank, hit in enumerate(hits, start=1):
        if not any(
            hit["path"].endswith(item["path"]) and item["quote"] in hit["content"]
            for item in relevant
        ):
            continue
        return rank
    return None


def evaluate(spec, binary, config, db, limit, vector_weight, fts_weight):
    ranks = []
    details = []
    for query in spec["queries"]:
        hits = search(binary, config, db, query["query"], limit, vector_weight, fts_weight)
        rank = first_relevant_rank(hits, query["relevant"])
        ranks.append(rank)
        details.append(
            {
                "id": query["id"],
                "query": query["query"],
                "rank": rank,
                "top": [
                    {"path": hit["path"], "score": round(hit["score"], 4)}
                    for hit in hits[:3]
                ],
            }
        )
    metrics = {
        f"recall@{k}": sum(1 for rank in ranks if rank is not None and rank <= k) / len(ranks)
        for k in K_VALUES
    }
    metrics["mrr@10"] = sum(1.0 / rank for rank in ranks if rank is not None and rank <= 10) / len(ranks)
    return metrics, details


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", default=str(Path(__file__).resolve().parent.parent))
    parser.add_argument("--binary", default=None)
    parser.add_argument("--config", default=None)
    parser.add_argument("--db", default=None)
    parser.add_argument("--limit", type=int, default=10)
    parser.add_argument(
        "--weights",
        default="0.5,0.5;0.4,0.6;0.6,0.4;1,0;0,1",
        help="多组权重，用 ; 分隔，每组为 向量权重,FTS权重",
    )
    parser.add_argument("--reindex", action="store_true", help="删除旧数据库后重建")
    parser.add_argument("--out", default=None, help="把完整结果写入 JSON 文件")
    args = parser.parse_args()

    repo = Path(args.repo).resolve()
    binary = args.binary or str(repo / "target" / "debug" / "sidemem")
    config = args.config or str(repo / "config.toml")
    db = args.db or str(Path(tempfile.gettempdir()) / "sidemem-eval" / "eval.db")
    spec = json.loads((repo / "eval" / "queries.json").read_text(encoding="utf-8"))

    if not Path(binary).exists():
        raise SystemExit(f"找不到可执行文件 {binary}，请先 cargo build")
    validate_labels(repo, spec)

    Path(db).parent.mkdir(parents=True, exist_ok=True)
    if args.reindex and Path(db).exists():
        Path(db).unlink()
    index_corpus(repo, binary, config, db, spec["corpus"])

    all_results = {}
    header = "| 向量权重 | FTS 权重 | " + " | ".join(f"R@{k}" for k in K_VALUES) + " | MRR@10 |"
    print(header)
    print("| --- | --- | " + " | ".join("---" for _ in K_VALUES) + " | --- |")
    for vector_weight, fts_weight in parse_weights(args.weights):
        metrics, details = evaluate(
            spec, binary, config, db, args.limit, vector_weight, fts_weight
        )
        all_results[f"{vector_weight},{fts_weight}"] = {
            "metrics": metrics,
            "details": details,
        }
        row = [
            f"{vector_weight:g}",
            f"{fts_weight:g}",
            *(f"{metrics[f'recall@{k}']:.3f}" for k in K_VALUES),
            f"{metrics['mrr@10']:.3f}",
        ]
        print("| " + " | ".join(row) + " |")

    default = all_results.get("0.5,0.5")
    if default:
        misses = [item for item in default["details"] if item["rank"] is None]
        if misses:
            print("\n默认权重下未命中的查询：")
            for item in misses:
                print(f"- {item['id']}: {item['query']}")

    if args.out:
        out_path = Path(args.out)
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(
            json.dumps(all_results, ensure_ascii=False, indent=2), encoding="utf-8"
        )
        print(f"\n完整结果已写入 {args.out}")


if __name__ == "__main__":
    main()
