@echo off
py -3 -V >nul 2>nul
if not errorlevel 1 goto :use_py
where python >nul 2>nul
if not errorlevel 1 goto :use_python
echo npm_publish: Python 3 was not found on PATH. 1>&2
exit /b 1

:use_py
py -3 -B -X utf8 "%~dp0npm_publish.py" %*
exit /b %ERRORLEVEL%

:use_python
python -B -X utf8 "%~dp0npm_publish.py" %*
exit /b %ERRORLEVEL%
