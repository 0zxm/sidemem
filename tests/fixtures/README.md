# 测试 fixture 来源与许可

抽取测试用的最小样本文件。全部体积很小（< 10 KB），用于让 `src/extract.rs` 与
`src/indexer.rs` 的测试**真实执行抽取路径**，而不是只断言扩展名判断。

| 文件 | 大小 | 来源 | 许可 |
| --- | --- | --- | --- |
| `minimal.pdf` | 656 B | 本仓库手写：未压缩的 PDF 1.4，含两行 ASCII 文本 | 本仓库自有 |
| `empty.pdf` | 578 B | 本仓库手写：内容流里只有空格，用来验证「无文本」分支 | 本仓库自有 |
| `basic.docx` | 1.9 KB | 本仓库手工构造的 OOXML：标题样式、段落、表格、`mc:AlternateContent` | 本仓库自有 |
| `nested_tables.doc` | 9.2 KB | 取自 [rwml](https://github.com/HyunjoJung/rwml) 仓库的 `corpus/public/benchmark/sample/nested_tables.doc`（由该仓库自有的 synthetic 输入经 LibreOffice 导出） | MIT（rwml 仓库许可） |

`nested_tables.doc` 的 SHA-256：`9997f2b1eaa132c23e96d133c8b1e26f5df0f86702ae96e5655a3edf56e238fd`

## 重新生成自有 fixture

`minimal.pdf` / `empty.pdf` / `basic.docx` 由确定性脚本生成（固定时间戳、固定对象顺序），
如需修改请保持可复现，不要用会写入当前时间的工具重新打包。

## 为什么不用 `textutil` 生成的 docx

macOS 自带的 `textutil -convert docx` 产出的包**不含 `word/styles.xml`**，正文里也没有
`w:pStyle` 与 `w:tbl`（实测），无法覆盖标题与表格的解析分支；
`textutil -convert doc` 产出的 `.doc` 甚至不是合规的 CFB 复合文档
（`cfb` 与 `rwml` 都报 `Malformed MiniFAT`），不能当 fixture。
