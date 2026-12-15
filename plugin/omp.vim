if exists('g:loaded_omp_rust')
  finish
endif
let g:loaded_omp_rust = 1

command! OmpOpen call omp#open()
