let s:root = fnamemodify(expand('<sfile>:p'), ':h:h')
let s:host = 0

function! omp#host() abort
  if s:host > 0 && jobwait([s:host], 0)[0] == -1
    return s:host
  endif
  let binary = s:root . '/target/release/vim-omp'
  if !executable(binary)
    echoerr 'omp.vim: build Rust host with cargo build --release in ' . s:root
    return 0
  endif
  let s:host = jobstart([binary], {'rpc': v:true, 'on_exit': function('omp#on_exit')})
  if s:host <= 0
    echoerr 'omp.vim: could not start Rust host'
    let s:host = 0
  endif
  return s:host
endfunction

function! omp#on_exit(job, code, event) abort
  if a:job == s:host
    let s:host = 0
    let g:omp_statusline = 'Agent offline'
    let g:omp_divider = ''
    redrawstatus
  endif
endfunction

function! omp#event(name, ...) abort
  let host = omp#host()
  if host > 0
    call call('rpcnotify', [host, a:name] + a:000)
  endif
endfunction

function! omp#open() abort
  call omp#event('open')
endfunction

function! omp#statusline() abort
  return get(g:, 'omp_statusline', 'Agent offline')
endfunction

function! omp#divider() abort
  return get(g:, 'omp_divider', '')
endfunction

function! omp#history_items() abort
  return get(g:, 'omp_history_items', [])
endfunction

function! omp#history_select(index) abort
  call omp#event('history-select', a:index)
endfunction

augroup omp_rust_resize
  autocmd!
  autocmd VimResized,WinResized * if s:host > 0 && jobwait([s:host], 0)[0] == -1 | call rpcnotify(s:host, 'resize') | endif
  autocmd OptionSet ambiwidth,tabstop if s:host > 0 && jobwait([s:host], 0)[0] == -1 | call rpcnotify(s:host, 'resize') | endif
augroup END
