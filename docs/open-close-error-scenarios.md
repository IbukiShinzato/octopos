# open/close フォールトインジェクション（1プロセス）

| システムコール         | 挿入箇所                | 破損オブジェクト | エラーシナリオ                                                  |
| ---------------------- | ----------------------- | ---------------- | --------------------------------------------------------------- |
| open()（既存ファイル） | `log::begin_op()`       | LogInner         | トランザクションを開始する際にエラーが発生                      |
|                        | `Inode::dup()`          | InodeMeta        | パス探索の開始時にInodeの参照数を増加させる際にエラーが発生     |
|                        | `Path::resolve_inner()` | InodeInner       | パス名から対象Inodeを解決する際にエラーが発生                   |
|                        | `Directory::lookup()`   | BufData          | ディレクトリエントリを読み出して探索する際にエラーが発生        |
|                        | `sys_open()`            | InodeInner       | 対象Inodeの種別を確認し、オープン可否を判定する際にエラーが発生 |
|                        | `File::alloc()`         | FileMeta         | 空きFileを探索する際にエラーが発生                              |
|                        | `log::commit()`         | LogInner         | ログヘッダに登録されたブロック数を確認する際にエラーが発生      |
| open()（新規作成）     | `log::begin_op()`       | LogInner         | トランザクションを開始する際にエラーが発生                      |
|                        | `Inode::alloc()`        | BufData          | 新しいInode番号を割り当てる際にエラーが発生                     |
|                        | `Inode::get()`          | InodeMeta        | 空きInodeを探索する際にエラーが発生                             |
|                        | `Inode::create()`       | InodeInner       | 新規で使用するInodeを初期化する際にエラーが発生                 |
|                        | `Directory::link()`     | BufData          | 親ディレクトリに新しいエントリを追加する際にエラーが発生        |
|                        | `log::write()`          | LogInner.header  | 更新対象ブロック番号をログヘッダに登録する際にエラーが発生      |
|                        | `Inode::put()`          | InodeMeta        | 親ディレクトリInodeの参照数を減少させる際にエラーが発生         |
|                        | `File::alloc()`         | FileMeta         | 空きFileを探索する際にエラーが発生                              |
|                        | `log::commit()`         | LogInner         | ログヘッダに登録されたブロック数を確認する際にエラーが発生      |
|                        | `Log::install_trans()`  | BufData          | ログ領域に書かれた内容を本来の領域へ反映する際にエラーが発生    |
|                        | `Log::write_head()`     | BufData          | ディスク上のログヘッダをクリアする際にエラーが発生              |
| close()                | `File::close()`         | FileMeta         | 対象Fileの参照数を減少させる際にエラーが発生                    |
|                        | `Inode::put()`          | InodeMeta        | 対象Inodeの参照数を減少させる際にエラーが発生                   |
|                        | `Inode::trunc()`        | BufData          | 削除対象Inodeが使用していたブロックを解放する際にエラーが発生   |
|                        | `Inode::update()`       | InodeInner       | 更新されたInodeの情報をBufDataに反映する際にエラーが発生        |
|                        | `log::commit()`         | LogInner         | ログヘッダに登録されたブロック数を確認する際にエラーが発生      |
|                        | `Pipe::close()`         | PipeInner        | 対象Pipeの読み出し端または書き込み端を閉じる際にエラーが発生    |
