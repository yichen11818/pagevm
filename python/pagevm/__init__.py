"""PageVM — Zero-dependency Python SDK for Virtual Memory over compressed FM-Index."""

from .client import PageVM, PageVMError
from .rlm import RecursiveWorkspace, openai_compatible_llm

__all__ = ["PageVM", "PageVMError", "RecursiveWorkspace", "openai_compatible_llm"]
__version__ = "0.3.0"
